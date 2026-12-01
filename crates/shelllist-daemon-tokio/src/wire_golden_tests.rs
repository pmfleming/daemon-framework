//! Exact output records. The client parses these lines, so they stay
//! byte-stable; the encoded paths must write what the value paths write.
use crate::transport_tests::route;
use anyhow::Result;
use serde_json::{Value, json, value::RawValue};
use shelllist_daemon_core::{ApiIdentity, Correlation, RouteKind, wire::SharedEvent};
use std::sync::Arc;
use std::time::Duration;

use super::{BasicCorrelation, EventCorrelation, OutputCommand, OutputState, emit_command};

// Captured from the output actor before encoded events existed.
const GOLDEN: &[&str] = &[
    r#"{"id":"view::sub","kind":"response","ok":true,"response":{"data":{"subscription":{"id":"s-1"}},"ok":true,"protocol":"bar-api","version":1},"route":{"consumerId":"view","generation":3,"kind":"subscription","localId":"same-local-id"}}"#,
    r#"{"event":{"data":{"label":"é \"q\"\n","nested":{"a":[1.5,null,true],"z":1},"percentage":42},"event":"subscribed","protocol":"bar-api","stream":"battery.changed","subscription_id":"s-1","version":1},"kind":"event","route":{"consumerId":"view","generation":3,"kind":"subscription","localId":"same-local-id"},"stream":"battery.changed"}"#,
    r#"{"event":{"data":{"percentage":43},"event":"changed","protocol":"bar-api","stream":"battery.changed","subscription_id":"s-1","version":1},"kind":"event","route":{"consumerId":"view","generation":3,"kind":"subscription","localId":"same-local-id"},"stream":"battery.changed"}"#,
    r#"{"event":{"a":1,"b":2},"kind":"event","stream":"plain"}"#,
    r#"{"kind":"response","id":"view::call","ok":true,"response":{"protocol":"bar-api","version":1,"ok":true,"data":{"z":1,"a":2}},"route":{"consumerId":"view","localId":"same-local-id","generation":3,"kind":"call"}}"#,
    r#"{"error":"refused","id":"plain-call","kind":"response","ok":false}"#,
    r#"{"error":"socket request reply unavailable; reconcile state, never replay effects","id":"view::call2","kind":"response","ok":false,"outcome":"outcome-unknown","route":{"consumerId":"view","generation":3,"kind":"call","localId":"same-local-id"}}"#,
    r#"{"error":"missing field `op` at line 1 column 2","kind":"protocol-error"}"#,
    r#"{"error":"gone","kind":"transport-error","outcome":"transport-generation-failure"}"#,
    r#"{"id":"bye","kind":"response","ok":true,"response":{"shutdown":true}}"#,
];

const API: ApiIdentity = ApiIdentity::new("bar-api", 1);

fn text(bytes: &[u8]) -> Vec<String> {
    std::str::from_utf8(bytes)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn encoded(value: &Value) -> Arc<RawValue> {
    RawValue::from_string(value.to_string()).unwrap().into()
}

fn initial_data() -> Value {
    json!({"percentage":42,"label":"é \"q\"\n","nested":{"z":1,"a":[1.5,null,true]}})
}

/// One bar-style event, either as a value tree or as a shared envelope.
fn event(shared: bool, kind: &str, subscription: &str, data: &Value) -> OutputCommand {
    if shared {
        let event = SharedEvent::new(
            API,
            "battery.changed",
            kind,
            Correlation::Subscription(subscription),
            encoded(data),
        );
        OutputCommand::SharedEvent {
            correlation: EventCorrelation::subscription(&event),
            event,
        }
    } else {
        OutputCommand::Event {
            stream: "battery.changed".into(),
            event: json!({"protocol":"bar-api","version":1,"stream":"battery.changed",
                "event":kind,"subscription_id":subscription,"data":data}),
        }
    }
}

fn acknowledgement(id: &str, route: Option<shelllist_daemon_core::ClientRoute>) -> OutputCommand {
    OutputCommand::Response {
        id: format!("view::{id}"),
        result: Ok(
            json!({"protocol":"bar-api","version":1,"ok":true,"data":{"subscription":{"id":id}}}),
        ),
        cancelled_request_id: None,
        route,
    }
}

async fn records(shared: bool) -> Result<Vec<String>> {
    let mut state = OutputState::new(BasicCorrelation, 8);
    let mut bytes = Vec::new();
    let call = route("view", 3, RouteKind::Call);
    // An event before its acknowledgement is held, then follows the reply.
    let commands = vec![
        event(shared, "subscribed", "s-1", &initial_data()),
        OutputCommand::Response {
            id: "view::sub".into(),
            result: Ok(
                json!({"protocol":"bar-api","version":1,"ok":true,"data":{"subscription":{"id":"s-1"}}}),
            ),
            cancelled_request_id: None,
            route: Some(route("view", 3, RouteKind::Subscription)),
        },
        event(shared, "changed", "s-1", &json!({"percentage":43})),
        // Untracked: no subscription, no route.
        OutputCommand::Event {
            stream: "plain".into(),
            event: json!({"b":2,"a":1}),
        },
        OutputCommand::EncodedResponse {
            id: "view::call".into(),
            response: RawValue::from_string(
                r#"{"protocol":"bar-api","version":1,"ok":true,"data":{"z":1,"a":2}}"#.into(),
            )?,
            route: Some(call.clone()),
        },
        OutputCommand::Response {
            id: "plain-call".into(),
            result: Err("refused".into()),
            cancelled_request_id: None,
            route: None,
        },
        OutputCommand::RequestError {
            id: "view::call2".into(),
            outcome: "outcome-unknown",
            message: "socket request reply unavailable; reconcile state, never replay effects"
                .into(),
            route: Some(call),
        },
        OutputCommand::ProtocolError("missing field `op` at line 1 column 2".into()),
        OutputCommand::TransportError("gone".into()),
        OutputCommand::Shutdown("bye".into()),
    ];
    for command in commands {
        emit_command(&mut bytes, &mut state, command).await?;
    }
    Ok(text(&bytes))
}

#[tokio::test]
async fn value_records_are_byte_stable() -> Result<()> {
    assert_eq!(records(false).await?, GOLDEN);
    Ok(())
}

#[tokio::test]
async fn shared_events_write_the_same_records_as_value_events() -> Result<()> {
    assert_eq!(records(true).await?, GOLDEN);
    Ok(())
}

#[tokio::test]
async fn shared_untracked_events_carry_no_route() -> Result<()> {
    let mut state = OutputState::new(BasicCorrelation, 2);
    let mut bytes = Vec::new();
    let data = json!({"b":2,"a":1});
    let event = SharedEvent::new(
        API,
        "x.changed",
        "changed",
        Correlation::None,
        encoded(&data),
    );
    let value = shelllist_daemon_core::wire::Event::new(
        API,
        "x.changed",
        "changed",
        Correlation::None,
        data,
    )
    .into_value()?;
    emit_command(
        &mut bytes,
        &mut state,
        OutputCommand::SharedEvent {
            correlation: EventCorrelation::subscription(&event),
            event,
        },
    )
    .await?;
    emit_command(
        &mut bytes,
        &mut state,
        OutputCommand::Event {
            stream: "x.changed".into(),
            event: value,
        },
    )
    .await?;
    let lines = text(&bytes);
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0], lines[1]);
    assert!(!lines[0].contains("route"));
    Ok(())
}

// Suppression, terminal cleanup and buffering act on the correlation the
// producer states, exactly as on the policy's reading of a value event.
#[tokio::test]
async fn shared_events_follow_cancellation_and_terminal_cleanup() -> Result<()> {
    let mut state = OutputState::new(BasicCorrelation, 4);
    let mut bytes = Vec::new();
    let data = json!({"n":1});
    emit_command(&mut bytes, &mut state, acknowledgement("live", None)).await?;
    emit_command(&mut bytes, &mut state, acknowledgement("op", None)).await?;
    emit_command(
        &mut bytes,
        &mut state,
        event(true, "changed", "live", &data),
    )
    .await?;
    emit_command(
        &mut bytes,
        &mut state,
        OutputCommand::Cancelled("live".into()),
    )
    .await?;
    emit_command(
        &mut bytes,
        &mut state,
        event(true, "changed", "live", &data),
    )
    .await?;
    // A terminal operation event is delivered, then ends its ID.
    let last = SharedEvent::new(
        API,
        "op.progress",
        "done",
        Correlation::Request("op"),
        encoded(&data),
    );
    emit_command(
        &mut bytes,
        &mut state,
        OutputCommand::SharedEvent {
            event: last.clone(),
            correlation: EventCorrelation {
                id: Some("op".into()),
                terminal: true,
            },
        },
    )
    .await?;
    emit_command(
        &mut bytes,
        &mut state,
        OutputCommand::SharedEvent {
            event: last,
            correlation: EventCorrelation {
                id: Some("op".into()),
                terminal: false,
            },
        },
    )
    .await?;
    let lines = text(&bytes);
    assert_eq!(lines.len(), 4, "{lines:?}");
    assert!(lines[2].contains(r#""subscription_id":"live""#));
    assert!(lines[3].contains(r#""request_id":"op""#));
    assert!(state.active_ids().is_empty());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn early_shared_events_age_out_and_abandoned_work_mutes_them() -> Result<()> {
    let age = Duration::from_secs(10);
    let mut state = OutputState::new(BasicCorrelation, 2).with_max_age(age);
    let mut bytes = Vec::new();
    let data = json!({"n":1});
    emit_command(
        &mut bytes,
        &mut state,
        event(true, "changed", "orphan", &data),
    )
    .await?;
    emit_command(
        &mut bytes,
        &mut state,
        event(true, "changed", "late", &data),
    )
    .await?;
    // Full and still young: the bound retires the transport, with a notice.
    let mut full = Vec::new();
    let mut young = OutputState::new(BasicCorrelation, 1).with_max_age(age);
    emit_command(&mut full, &mut young, event(true, "changed", "a", &data)).await?;
    assert!(
        emit_command(&mut full, &mut young, event(true, "changed", "b", &data))
            .await
            .is_err()
    );
    assert!(text(&full)[0].contains(r#""kind":"transport-error""#));
    // The reply of abandoned work names "late": its early event is dropped.
    emit_command(
        &mut bytes,
        &mut state,
        OutputCommand::Abandoned(crate::JsonPayload::Value(
            json!({"data":{"subscription":{"id":"late"}}}),
        )),
    )
    .await?;
    tokio::time::advance(age).await;
    emit_command(
        &mut bytes,
        &mut state,
        event(true, "changed", "fresh", &data),
    )
    .await?;
    emit_command(&mut bytes, &mut state, acknowledgement("orphan", None)).await?;
    emit_command(&mut bytes, &mut state, acknowledgement("late", None)).await?;
    emit_command(&mut bytes, &mut state, acknowledgement("fresh", None)).await?;
    let lines = text(&bytes);
    assert_eq!(lines.len(), 4, "{lines:?}");
    assert!(lines[3].contains(r#""subscription_id":"fresh""#));
    assert_eq!(state.active_ids(), ["fresh"]);
    Ok(())
}
