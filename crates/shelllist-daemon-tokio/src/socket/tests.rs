use super::{
    JsonlListener, JsonlSocketConfig, LocalJsonlService, NEXT_OWNER, SocketSession, new_owner,
    writer,
};
use crate::transport_tests::{route as client_route, within_seconds};
use crate::{BasicCorrelation, ServiceBoundary};
use anyhow::Result;
use serde_json::{Value, json};
use shelllist_daemon_core::RouteKind;
use std::{
    collections::HashMap,
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    sync::{Notify, oneshot},
};

struct Directory(std::path::PathBuf);
impl Directory {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!(
            "jsonl-socket-{}-{}",
            std::process::id(),
            NEXT_OWNER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&p).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).unwrap();
        Self(p)
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Service {
    boundary: ServiceBoundary,
    resources: Mutex<HashMap<String, String>>,
    entered: Notify,
    release: Notify,
    completed: Notify,
    disconnects: AtomicU64,
    // While set, disconnect cleanup waits for `release_disconnect`.
    hang_disconnect: std::sync::atomic::AtomicBool,
    release_disconnect: Notify,
    shared: Arc<serde_json::value::RawValue>,
}
impl Service {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            boundary: ServiceBoundary::with_limits(
                shelllist_daemon_core::ApiIdentity::new("test", 1),
                1,
                2,
                1024 * 1024,
                16 * 1024 * 1024,
            ),
            resources: Mutex::default(),
            entered: Notify::new(),
            release: Notify::new(),
            completed: Notify::new(),
            disconnects: AtomicU64::new(0),
            hang_disconnect: std::sync::atomic::AtomicBool::new(false),
            release_disconnect: Notify::new(),
            shared: serde_json::value::RawValue::from_string(
                json!({"z":"🦀 \"shared\"","a":[1,2]}).to_string(),
            )
            .unwrap()
            .into(),
        })
    }
}
fn decode(value: String) -> Result<Value> {
    Ok(serde_json::from_str(&value)?)
}
impl LocalJsonlService for Service {
    async fn call(
        &self,
        session: &SocketSession,
        method: &str,
        params: &serde_json::value::RawValue,
    ) -> Result<super::JsonPayload> {
        // "encoded-*" methods answer with JSON text, as daemons that encode
        // off-thread do; everything else takes the value path.
        let Some(echo) = method.strip_prefix("encoded-") else {
            return self.reply(session, method, params).await.map(Into::into);
        };
        // `reply` admits and encodes; hand its reply on as text.
        let text = self.reply(session, echo, params).await?.to_string();
        super::JsonPayload::encoded(text)
    }
    async fn subscribe(&self, session: &SocketSession, streams: Vec<String>) -> Result<Value> {
        self.subscribe_value(session, streams).await
    }
    async fn cancel(&self, session: &SocketSession, id: &str) -> Result<Value> {
        self.cancel_value(session, id).await
    }
    async fn disconnected(&self, session: &SocketSession) {
        self.disconnected_value(session).await;
    }
}
impl Service {
    async fn reply(
        &self,
        session: &SocketSession,
        method: &str,
        params: &serde_json::value::RawValue,
    ) -> Result<Value> {
        let admitted = match self
            .boundary
            .call(Some(session.owner()), method, params.get())
        {
            Ok(p) => p,
            Err(e) => return decode(e),
        };
        if method == "hold-op" {
            // An operation reporting progress before its acknowledgement.
            session
                .emit("test.changed", json!({"subscription_id":"op-late"}))
                .await?;
        }
        if method == "hold" || method == "hold-op" {
            self.entered.notify_one();
            self.release.notified().await;
            self.resources
                .lock()
                .unwrap()
                .insert("late".into(), session.owner().into());
            self.completed.notify_one();
        }
        if method == "burst-sync" {
            self.resources
                .lock()
                .unwrap()
                .insert("sync".into(), session.owner().into());
            let emitter = crate::EventEmitter::from(session.clone());
            for revision in 1..=64 {
                if emitter
                    .emit_sync("org.example.Test", "changed", json!({"revision":revision}))
                    .is_err()
                {
                    break;
                }
            }
            assert!(
                emitter.is_closed(),
                "bounded synchronous overflow must retire its owner"
            );
            self.completed.notify_one();
        }
        let value = if method == "large" {
            json!({"data": "🦀".repeat(2*1024*1024)})
        } else if method == "hold-op" {
            json!({"data":{"subscription":{"id":"op-late"}}})
        } else if method == "owned-status" {
            let params: Value = serde_json::from_str(params.get())?;
            let owned = params["id"].as_str().is_some_and(|id| {
                self.resources
                    .lock()
                    .unwrap()
                    .get(id)
                    .is_some_and(|owner| owner == session.owner())
            });
            json!({"owned": owned})
        } else {
            serde_json::from_str(params.get())?
        };
        decode(admitted.encode(&value))
    }
    async fn subscribe_value(
        &self,
        session: &SocketSession,
        streams: Vec<String>,
    ) -> Result<Value> {
        let admitted = match self.boundary.subscribe(Some(session.owner()), &streams) {
            Ok(p) => p,
            Err(e) => return decode(e),
        };
        // "ends" models a subscription whose task finished on its own: the
        // daemon forgets it. "pinned" models one the daemon refuses to cancel.
        let prefix = match streams.first().map(String::as_str) {
            Some("ends") => "ended",
            Some("pinned") => "pinned",
            _ => "s",
        };
        let id = format!("{prefix}-{}", NEXT_OWNER.fetch_add(1, Ordering::Relaxed));
        if prefix != "ended" {
            self.resources
                .lock()
                .unwrap()
                .insert(id.clone(), session.owner().into());
        }
        if streams == ["burst-preack"] {
            for revision in 1..=2 {
                session
                    .emit(
                        "test.changed",
                        json!({"subscription_id": id, "revision":revision}),
                    )
                    .await?;
            }
            self.entered.notify_one();
            self.release.notified().await;
        }
        if streams == ["shared"] {
            // One encoding of the data, shared by every subscriber.
            let event = shelllist_daemon_core::wire::SharedEvent::new(
                shelllist_daemon_core::ApiIdentity::new("test", 1),
                "test.changed",
                "subscribed",
                shelllist_daemon_core::Correlation::Subscription(&id),
                self.shared.clone(),
            );
            crate::EventEmitter::from(session.clone())
                .emit_shared(
                    "org.example.Test",
                    event.clone(),
                    crate::EventCorrelation::subscription(&event),
                )
                .await?;
        } else {
            session
                .emit(
                    "test.changed",
                    json!({"subscription_id": id, "data": {"first": true}}),
                )
                .await?;
        }
        decode(admitted.encode(&json!({"data":{"subscription":{"id":id}}})))
    }
    async fn cancel_value(&self, session: &SocketSession, id: &str) -> Result<Value> {
        let _admitted = self
            .boundary
            .cancel(Some(session.owner()), id)
            .map_err(anyhow::Error::msg)?;
        if id.starts_with("ended-") {
            return Ok(json!({"ok":false,"error":{"code":"request-not-found"}}));
        }
        if id.starts_with("pinned-") {
            return Ok(json!({"ok":false,"error":{"code":"busy"}}));
        }
        let mut resources = self.resources.lock().unwrap();
        let owned = resources
            .get(id)
            .is_some_and(|owner| owner == session.owner());
        if owned {
            resources.remove(id);
        }
        Ok(json!({"ok":owned}))
    }
    async fn disconnected_value(&self, session: &SocketSession) {
        if self.hang_disconnect.load(Ordering::SeqCst) {
            self.release_disconnect.notified().await;
        }
        self.resources
            .lock()
            .unwrap()
            .retain(|_, owner| owner != session.owner());
        self.disconnects.fetch_add(1, Ordering::SeqCst);
    }
}
struct Running {
    directory: Directory,
    path: std::path::PathBuf,
    stop: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<Result<()>>,
    service: Arc<Service>,
}
impl Running {
    async fn start(config: JsonlSocketConfig) -> Self {
        let directory = Directory::new();
        let listener = JsonlListener::bind(&directory.0, "test").await.unwrap();
        let path = listener.path().to_owned();
        let service = Service::new();
        let (stop, stopped) = oneshot::channel();
        let s = service.clone();
        let task = tokio::spawn(listener.serve(s, BasicCorrelation, config, async {
            let _ = stopped.await;
        }));
        Self {
            directory,
            path,
            stop,
            task,
            service,
        }
    }
    async fn finish(self) {
        let _ = self.stop.send(());
        within_seconds(3, self.task).await.unwrap().unwrap();
        assert!(!self.path.exists());
        drop(self.directory);
    }
}
async fn send(stream: &mut BufReader<UnixStream>, value: Value) {
    stream
        .get_mut()
        .write_all(format!("{value}\n").as_bytes())
        .await
        .unwrap();
}
async fn next(stream: &mut BufReader<UnixStream>) -> Value {
    next_with_bytes(stream).await.0
}
async fn next_with_bytes(stream: &mut BufReader<UnixStream>) -> (Value, usize) {
    let mut line = String::new();
    let bytes = within_seconds(3, stream.read_line(&mut line))
        .await
        .unwrap();
    assert!(bytes > 0);
    (serde_json::from_str(&line).unwrap(), bytes)
}
async fn until(mut predicate: impl FnMut() -> bool) {
    within_seconds(3, async {
        while !predicate() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
}
mod qualification;

#[test]
fn owner_identities_have_fresh_entropy_not_just_a_pid_and_counter() {
    let a = new_owner().unwrap();
    let b = new_owner().unwrap();
    let nonce_a = a.split(':').nth(1).unwrap();
    let nonce_b = b.split(':').nth(1).unwrap();
    assert_eq!(nonce_a.len(), 32);
    assert!(u128::from_str_radix(nonce_a, 16).is_ok());
    assert_ne!(nonce_a, nonce_b);
    assert!(a.starts_with("unix:") && b.starts_with("unix:"));
}

#[tokio::test(flavor = "current_thread")]
async fn event_overflows_retire_only_their_owner_and_keep_peers_responsive() {
    for pre_ack in [true, false] {
        let server = Running::start(JsonlSocketConfig {
            pending_event_limit: if pre_ack { 1 } else { 32 },
            ..Default::default()
        })
        .await;
        let mut client = BufReader::new(UnixStream::connect(&server.path).await.unwrap());
        let mut peer = BufReader::new(UnixStream::connect(&server.path).await.unwrap());
        let (request, completed) = if pre_ack {
            (
                json!({"id":"sub","op":"subscribe","streams":["burst-preack"]}),
                &server.service.entered,
            )
        } else {
            (
                json!({"id":"burst","op":"call","method":"burst-sync","params":{}}),
                &server.service.completed,
            )
        };
        send(&mut client, request).await;
        within_seconds(3, completed.notified()).await;
        until(|| server.service.disconnects.load(Ordering::SeqCst) > 0).await;
        assert!(server.service.resources.lock().unwrap().is_empty());
        if pre_ack {
            assert_eq!(next(&mut client).await["kind"], "transport-error");
            server.service.release.notify_one();
        }
        // Real EOF in both scenarios; no event may follow the pre-ack error.
        within_seconds(3, async {
            loop {
                let mut line = String::new();
                if client.read_line(&mut line).await.unwrap() == 0 {
                    break;
                }
                assert!(!pre_ack, "unexpected output after transport error");
            }
        })
        .await;
        // Accepted work can finish late; wait for its actual admission release.
        until(|| {
            server
                .service
                .boundary
                .call(Some(":probe"), "echo", "{}")
                .is_ok()
        })
        .await;
        send(
            &mut peer,
            json!({"id":"peer","op":"call","method":"echo","params":{"live":true}}),
        )
        .await;
        assert_eq!(next(&mut peer).await["response"]["live"], true);
        drop(peer);
        server.finish().await;
    }
}

#[tokio::test]
async fn filesystem_lock_stale_socket_modes_and_inode_cleanup() {
    let directory = Directory::new();
    fs::set_permissions(&directory.0, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(JsonlListener::bind(&directory.0, "test").await.is_err());
    fs::set_permissions(&directory.0, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(JsonlListener::bind(&directory.0, "../bad").await.is_err());
    fs::write(directory.0.join("test.sock"), "keep").unwrap();
    assert!(JsonlListener::bind(&directory.0, "test").await.is_err());
    fs::remove_file(directory.0.join("test.sock")).unwrap();
    symlink("absent", directory.0.join("test.sock")).unwrap();
    assert!(JsonlListener::bind(&directory.0, "test").await.is_err());
    fs::remove_file(directory.0.join("test.sock")).unwrap();
    let stale = std::os::unix::net::UnixListener::bind(directory.0.join("test.sock")).unwrap();
    drop(stale);
    let listener = JsonlListener::bind(&directory.0, "test").await.unwrap();
    assert_eq!(
        fs::metadata(listener.path()).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert!(JsonlListener::bind(&directory.0, "test").await.is_err());
    fs::remove_file(listener.path()).unwrap();
    fs::write(listener.path(), "replacement").unwrap();
    drop(listener);
    assert_eq!(
        fs::read_to_string(directory.0.join("test.sock")).unwrap(),
        "replacement"
    );
}
#[tokio::test]
async fn routes_early_events_release_and_connection_ownership() {
    let server = Running::start(JsonlSocketConfig::default()).await;
    let mut a = BufReader::new(UnixStream::connect(&server.path).await.unwrap());
    let mut b = BufReader::new(UnixStream::connect(&server.path).await.unwrap());
    let call_route = client_route("view", 2, RouteKind::Call);
    send(
        &mut a,
        json!({"op":"call","id":"read","method":"echo","params":{"live":true},"route":call_route}),
    )
    .await;
    let response = next(&mut a).await;
    assert_eq!(response["route"], json!(call_route));
    assert_eq!(response["response"]["live"], true);
    let route = client_route("view", 2, RouteKind::Subscription);
    send(
        &mut a,
        json!({"op":"subscribe","id":"sub","streams":["test.changed"],"route":route}),
    )
    .await;
    let ack = next(&mut a).await;
    assert_eq!(ack["route"], json!(route));
    let id = ack["response"]["data"]["subscription"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let event = next(&mut a).await;
    assert_eq!(event["route"], json!(route));
    let control_route = client_route("view", 2, RouteKind::Control);
    send(
        &mut b,
        json!({"op":"cancel","id":"foreign","request_id":id,"route":control_route}),
    )
    .await;
    let response = next(&mut b).await;
    assert_eq!(response["route"], json!(control_route));
    assert_eq!(response["response"]["ok"], false);
    send(&mut a,json!({"op":"release","id":"release","route":{"consumerId":"view","localId":"release","generation":2,"kind":"control"}})).await;
    assert_eq!(next(&mut a).await["response"]["released"], 1);
    assert!(server.service.resources.lock().unwrap().is_empty());
    send(
        &mut a,
        json!({"op":"subscribe","id":"again","streams":["test.changed"]}),
    )
    .await;
    next(&mut a).await;
    next(&mut a).await;
    drop(a);
    until(|| server.service.resources.lock().unwrap().is_empty()).await;
    drop(b);
    server.finish().await;
}
#[tokio::test]
async fn encoded_replies_reach_the_wire_unchanged_and_still_correlate() {
    let server = Running::start(JsonlSocketConfig::default()).await;
    let mut client = BufReader::new(UnixStream::connect(&server.path).await.unwrap());
    let route = client_route("view", 3, RouteKind::Call);
    let params = json!({"text":"quote \" and 🦀","nested":{"list":[1,2,3]}});
    send(
        &mut client,
        json!({"op":"call","id":"value","method":"echo","params":params,"route":route}),
    )
    .await;
    let by_value = next(&mut client).await;
    send(
        &mut client,
        json!({"op":"call","id":"text","method":"encoded-echo","params":params,"route":route}),
    )
    .await;
    let mut by_text = next(&mut client).await;
    assert_eq!(by_text["id"], "text");
    by_text["id"] = json!("value");
    assert_eq!(
        by_text, by_value,
        "both reply paths produce the same envelope"
    );
    assert_eq!(by_value["response"]["text"], "quote \" and 🦀");
    drop(client);
    server.finish().await;
}

// Encoded events reach each session as the value event record would, with
// that session's subscription and route, from one shared encoding.
#[tokio::test]
async fn shared_events_reach_every_session_from_one_encoding() {
    let server = Running::start(JsonlSocketConfig::default()).await;
    let mut lines = Vec::new();
    let mut clients = Vec::new();
    for consumer in ["a", "b"] {
        let mut client = BufReader::new(UnixStream::connect(&server.path).await.unwrap());
        let route = client_route(consumer, 1, RouteKind::Subscription);
        send(
            &mut client,
            json!({"op":"subscribe","id":"sub","streams":["shared"],"route":route}),
        )
        .await;
        let ack = next(&mut client).await;
        let id = ack["response"]["data"]["subscription"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let mut line = String::new();
        within_seconds(3, client.read_line(&mut line))
            .await
            .unwrap();
        let mut expected = json!({
            "kind": "event",
            "stream": "test.changed",
            "event": {"protocol":"test","version":1,"stream":"test.changed","event":"subscribed",
                "subscription_id": id, "data": {"z":"🦀 \"shared\"","a":[1,2]}},
        });
        expected["route"] = json!(route);
        assert_eq!(
            line,
            format!("{expected}\n"),
            "the value record, byte for byte"
        );
        lines.push(line);
        clients.push(client);
    }
    assert_ne!(
        lines[0], lines[1],
        "each session names its own subscription"
    );
    // Both sessions released their copies of the shared text.
    until(|| Arc::strong_count(&server.service.shared) == 1).await;
    drop(clients);
    server.finish().await;
}

#[test]
fn basic_encoded_probe_matches_value_correlation() {
    use crate::CorrelationPolicy;
    use serde_json::value::RawValue;
    for response in [
        json!({"data":{"subscription":{"id":"s-1"}}}),
        json!({"data":{"subscription":{"id":"esc\"aped\\id"}}}),
        json!({"ok":true,"data":{"subscription":{"id":"s-2","other":[1,{"x":null}]},"more":"x"}}),
        json!({"data":{"subscription":{"id":7}}}),
        json!({"data":{"subscription":null}}),
        json!({"data":"not-an-object"}),
        json!({"data":null}),
        json!({"ok":false,"error":{"code":"busy"}}),
        json!([1, 2, 3]),
        json!("text"),
    ] {
        let raw = RawValue::from_string(response.to_string()).unwrap();
        assert_eq!(
            BasicCorrelation.encoded_response_id(&raw),
            BasicCorrelation.response_id(&response),
            "{response}"
        );
    }
    // Shapes `json!` cannot produce: arrays where objects are expected, and
    // duplicate keys (`Value` keeps the last one).
    for text in [
        r#"[{"subscription":{"id":"x"}}]"#,
        r#"{"data":[{"id":"x"}]}"#,
        r#"{"data":[{"subscription":{"id":"x"}}]}"#,
        r#"{"data":{"subscription":["x"]}}"#,
        r#"{"data":{"subscription":{"id":"a"},"subscription":{"id":"b"}}}"#,
        r#"{"data":{"subscription":{"id":"a","id":"b"}}}"#,
        r#"{"data":{"subscription":{"id":"a"}},"data":null}"#,
        r#"{"data":null,"data":{"subscription":{"id":"late"}}}"#,
        r#"{"d\u0061ta":{"subscription":{"id":"escaped-key"}}}"#,
    ] {
        let raw = RawValue::from_string(text.to_owned()).unwrap();
        let value: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(
            BasicCorrelation.encoded_response_id(&raw),
            BasicCorrelation.response_id(&value),
            "{text}"
        );
    }
}

#[test]
fn release_settles_only_absent_ids_beyond_successful_cancels() {
    use crate::jsonl::release_settled;
    assert!(release_settled(&json!({"ok":true})));
    assert!(release_settled(&json!({"data":{"cancelled":"s-1"}})));
    assert!(release_settled(
        &json!({"ok":false,"error":{"code":"request-not-found","message":"gone"}})
    ));
    assert!(!release_settled(&json!({"ok":false})));
    assert!(!release_settled(
        &json!({"ok":false,"error":{"code":"busy"}})
    ));
}

async fn subscribe_routed(
    stream: &mut BufReader<UnixStream>,
    id: &str,
    streams: Value,
    route: &shelllist_daemon_core::ClientRoute,
) {
    send(
        stream,
        json!({"op":"subscribe","id":id,"streams":streams,"route":route}),
    )
    .await;
    let ack = next(stream).await;
    assert_eq!(ack["id"], id);
    assert!(ack["response"]["data"]["subscription"]["id"].is_string());
    assert_eq!(next(stream).await["kind"], "event");
}

// Regression: Shelllist's Updates panel dropped the shared bar-daemon socket
// when a consumer released a subscription whose task had already ended.
#[tokio::test]
async fn release_of_an_ended_subscription_keeps_the_session() {
    let server = Running::start(JsonlSocketConfig::default()).await;
    let mut client = BufReader::new(UnixStream::connect(&server.path).await.unwrap());
    let route = client_route("view", 3, RouteKind::Subscription);
    subscribe_routed(&mut client, "ended", json!(["ends"]), &route).await;
    subscribe_routed(&mut client, "live", json!(["test.changed"]), &route).await;
    send(&mut client,json!({"op":"release","id":"release","route":{"consumerId":"view","localId":"release","generation":3,"kind":"control"}})).await;
    let released = next(&mut client).await;
    assert_eq!(released["ok"], true, "{released}");
    assert_eq!(released["response"]["released"], 2);
    assert!(server.service.resources.lock().unwrap().is_empty());
    // Same connection still serves, and the released IDs are no longer owned.
    send(&mut client,json!({"op":"release","id":"again","route":{"consumerId":"view","localId":"again","generation":3,"kind":"control"}})).await;
    assert_eq!(next(&mut client).await["response"]["released"], 0);
    send(
        &mut client,
        json!({"op":"call","id":"echo","method":"echo","params":{"live":true}}),
    )
    .await;
    assert_eq!(next(&mut client).await["response"]["live"], true);
    assert_eq!(server.service.disconnects.load(Ordering::SeqCst), 0);
    drop(client);
    server.finish().await;
}

#[tokio::test]
async fn release_refused_by_the_daemon_still_retires_the_session() {
    let server = Running::start(JsonlSocketConfig::default()).await;
    let mut client = BufReader::new(UnixStream::connect(&server.path).await.unwrap());
    let route = client_route("view", 4, RouteKind::Subscription);
    subscribe_routed(&mut client, "pinned", json!(["pinned"]), &route).await;
    send(&mut client,json!({"op":"release","id":"release","route":{"consumerId":"view","localId":"release","generation":4,"kind":"control"}})).await;
    // Ownership is uncertain, so owner loss must clean up: the server closes.
    // The outcome-unknown reply races that close and may not be delivered.
    within_seconds(3, async {
        loop {
            let mut line = String::new();
            if client.read_line(&mut line).await.unwrap() == 0 {
                break;
            }
            let reply: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(reply["id"], "release", "{reply}");
            assert_eq!(reply["outcome"], "outcome-unknown", "{reply}");
        }
    })
    .await;
    until(|| server.service.disconnects.load(Ordering::SeqCst) > 0).await;
    server.finish().await;
}

#[tokio::test]
async fn saturated_requests_leave_controls_available_and_shutdown_drains_accepted_work() {
    let server = Running::start(JsonlSocketConfig {
        max_in_flight_requests: 1,
        ..Default::default()
    })
    .await;
    let mut client = BufReader::new(UnixStream::connect(&server.path).await.unwrap());
    send(
        &mut client,
        json!({"op":"call","id":"held","method":"hold"}),
    )
    .await;
    within_seconds(3, server.service.entered.notified()).await;
    for request in [
        json!({"op":"call","id":"rejected","method":"echo"}),
        json!({"op":"subscribe","id":"rejected","streams":[]}),
    ] {
        send(&mut client, request).await;
        let response = next(&mut client).await;
        assert_eq!(response["id"], "rejected");
        assert_eq!(response["outcome"], "rejected-before-dispatch");
    }
    send(
        &mut client,
        json!({"op":"cancel","id":"control","request_id":"absent"}),
    )
    .await;
    assert_eq!(next(&mut client).await["id"], "control");
    send(&mut client, json!({"op":"shutdown","id":"done"})).await;
    // Shutdown waits for the already-admitted effect; it must not acknowledge early.
    let mut line = String::new();
    assert!(
        tokio::time::timeout(Duration::from_millis(20), client.read_line(&mut line))
            .await
            .is_err()
    );
    server.service.release.notify_one();
    assert_eq!(next(&mut client).await["id"], "held");
    let response = next(&mut client).await;
    assert_eq!(response["id"], "done");
    assert_eq!(response["response"]["shutdown"], true);
    until(|| server.service.resources.lock().unwrap().is_empty()).await;
    server.finish().await;
}

#[tokio::test]
async fn deadlines_do_not_abort_effects_or_free_shared_admission_and_late_work_is_cleaned() {
    let server = Running::start(JsonlSocketConfig {
        request_timeout: Duration::from_millis(30),
        ..Default::default()
    })
    .await;
    let mut a = BufReader::new(UnixStream::connect(&server.path).await.unwrap());
    let route = client_route("view", 2, RouteKind::Call);
    send(
        &mut a,
        json!({"op":"call","id":"effect","method":"hold","route":route}),
    )
    .await;
    server.service.entered.notified().await;
    let response = next(&mut a).await;
    assert_eq!(response["route"], json!(route));
    assert_eq!(response["outcome"], "outcome-unknown");
    assert!(
        server
            .service
            .boundary
            .call(Some(":dbus-owner"), "another", "{}")
            .is_err()
    );
    send(
        &mut a,
        json!({"op":"cancel","id":"control","request_id":"none"}),
    )
    .await;
    assert_eq!(next(&mut a).await["id"], "control");
    drop(a);
    until(|| server.service.disconnects.load(Ordering::SeqCst) > 0).await;
    server.service.release.notify_one();
    server.service.completed.notified().await;
    until(|| {
        server.service.disconnects.load(Ordering::SeqCst) > 1
            && server.service.resources.lock().unwrap().is_empty()
    })
    .await;
    assert!(
        server
            .service
            .boundary
            .call(Some(":dbus-owner"), "another", "{}")
            .is_ok()
    );
    server.finish().await;
}
#[tokio::test]
async fn fragmented_utf8_oversized_frame_resynchronization_and_long_response() {
    let server = Running::start(JsonlSocketConfig {
        maximum_request_bytes: 256,
        ..Default::default()
    })
    .await;
    let mut a = BufReader::new(UnixStream::connect(&server.path).await.unwrap());
    // Blank records are silent; malformed JSON and invalid routes never dispatch.
    a.get_mut().write_all(b"\n \n{\n{\"op\":\"call\",\"id\":\"bad\",\"method\":\"hold\",\"route\":{\"consumerId\":\"v\",\"localId\":\"l\",\"generation\":1,\"kind\":\"control\"}}\n")
        .await.unwrap();
    for _ in 0..2 {
        assert_eq!(next(&mut a).await["kind"], "protocol-error");
    }
    let bytes = format!(
        "{}\n",
        json!({"op":"call","id":"unicode","method":"echo","params":{"text":"你好 🦀"}})
    )
    .into_bytes();
    for byte in bytes {
        a.get_mut().write_all(&[byte]).await.unwrap();
    }
    assert_eq!(next(&mut a).await["response"]["text"], "你好 🦀");
    a.get_mut()
        .write_all(format!("{}\n", "x".repeat(257)).as_bytes())
        .await
        .unwrap();
    assert_eq!(next(&mut a).await["kind"], "protocol-error");
    send(&mut a, json!({"op":"call","id":"large","method":"large"})).await;
    assert_eq!(
        next(&mut a).await["response"]["data"]
            .as_str()
            .unwrap()
            .len(),
        8 * 1024 * 1024
    );
    send(&mut a, json!({"op":"shutdown","id":"done"})).await;
    assert_eq!(next(&mut a).await["response"]["shutdown"], true);
    drop(a);
    server.finish().await;
}
#[tokio::test]
async fn stalled_reader_and_response_limits_close_owner_without_blocking_others() {
    let server = Running::start(JsonlSocketConfig {
        write_timeout: Duration::from_millis(50),
        ..Default::default()
    })
    .await;
    let mut a = BufReader::new(UnixStream::connect(&server.path).await.unwrap());
    send(&mut a, json!({"op":"call","id":"large","method":"large"})).await;
    until(|| server.service.disconnects.load(Ordering::SeqCst) > 0).await;
    let mut b = BufReader::new(UnixStream::connect(&server.path).await.unwrap());
    send(&mut b, json!({"op":"call","id":"ok","method":"echo"})).await;
    assert_eq!(next(&mut b).await["id"], "ok");
    drop(a);
    drop(b);
    server.finish().await;
    let (writer, _reader) = tokio::io::duplex(1);
    let mut writer = writer::DeadlineWriter::new(writer, 3, Duration::from_millis(10));
    assert!(writer.write_all(b"oversize").await.is_err());
}

#[test]
fn only_momentary_accept_errors_are_retried() {
    use std::io::{Error, ErrorKind};
    for errno in [
        rustix::io::Errno::MFILE,
        rustix::io::Errno::NFILE,
        rustix::io::Errno::NOMEM,
    ] {
        assert!(super::transient_accept_error(&Error::from_raw_os_error(
            errno.raw_os_error()
        )));
    }
    assert!(super::transient_accept_error(&Error::from(
        ErrorKind::ConnectionAborted
    )));
    for errno in [
        rustix::io::Errno::BADF,
        rustix::io::Errno::INVAL,
        rustix::io::Errno::NOTSOCK,
    ] {
        assert!(!super::transient_accept_error(&Error::from_raw_os_error(
            errno.raw_os_error()
        )));
    }
}

// A client that keeps sending while reading slowly must run into the in-flight
// limit; finished replies waiting for output space still hold admission.
#[tokio::test]
async fn admission_is_held_until_the_reply_is_queued() {
    use crate::output_actor::spawn_output_actor_with_writer;
    let (writer, mut reader) = tokio::io::duplex(1);
    let (output, task) = spawn_output_actor_with_writer(
        BasicCorrelation,
        1,
        16,
        crate::output_actor::DEFAULT_PENDING_EVENT_AGE,
        writer,
    );
    let _task = crate::AbortOnDrop(task.abort_handle());
    let session = SocketSession {
        owner: "unix:test:1".into(),
        output,
        closed: tokio::sync::watch::channel(false).0,
    };
    let service = Service::new();
    let slots = Arc::new(tokio::sync::Semaphore::new(3));
    let mut waiters = tokio::task::JoinSet::new();
    for id in ["a", "b", "c"] {
        let message =
            serde_json::from_value(json!({"op":"call","id":id,"method":"echo","params":{}}))
                .unwrap();
        waiters.spawn(super::execute_request(
            service.clone(),
            session.clone(),
            message,
            slots.clone().try_acquire_owned().unwrap(),
            super::RequestLimits {
                budget: Duration::from_secs(5),
                disconnect_timeout: Duration::from_secs(5),
                abandoned: crate::abandoned::AbandonedWork::new(1),
            },
        ));
    }
    // The writer is stalled and the queue holds one record, so at least one
    // finished reply cannot be queued yet and must keep its slot.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        slots.available_permits() < 3,
        "a reply blocked on output must not free its admission"
    );
    let drain = tokio::spawn(async move {
        let mut sink = Vec::new();
        let _ = tokio::io::AsyncReadExt::read_to_end(&mut reader, &mut sink).await;
    });
    within_seconds(3, async { while waiters.join_next().await.is_some() {} }).await;
    assert_eq!(
        slots.available_permits(),
        3,
        "queued replies release admission"
    );
    drain.abort();
}

async fn call(stream: &mut BufReader<UnixStream>, id: &str, method: &str) -> Value {
    send(
        stream,
        json!({"op":"call","id":id,"method":method,"params":{"live":true}}),
    )
    .await;
    let reply = next(stream).await;
    assert_eq!(reply["id"], id, "{reply}");
    reply
}
fn abandoned_rejection(reply: &Value) -> bool {
    reply["outcome"] == "rejected-before-dispatch"
        && reply["error"]
            .as_str()
            .is_some_and(|error| error.contains("still running without a reply"))
}
/// Polls until a call is dispatched again, i.e. abandoned work drained.
async fn until_calls_dispatch(stream: &mut BufReader<UnixStream>) {
    within_seconds(3, async {
        while abandoned_rejection(&call(stream, "probe", "echo").await) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
}

#[test]
fn abandoned_work_and_disconnect_limits_are_validated() {
    assert!(JsonlSocketConfig::default().validate().is_ok());
    for config in [
        JsonlSocketConfig {
            max_abandoned_requests: 0,
            ..Default::default()
        },
        JsonlSocketConfig {
            disconnect_timeout: Duration::ZERO,
            ..Default::default()
        },
        JsonlSocketConfig {
            pending_event_max_age: JsonlSocketConfig::default().request_timeout,
            ..Default::default()
        },
    ] {
        assert!(config.validate().is_err(), "{config:?}");
    }
}

// A hung backend used to keep every timed-out or orphaned task alive while each
// reconnect received fresh slots. Abandoned work is now bounded per listener.
#[tokio::test(flavor = "current_thread")]
async fn abandoned_calls_are_capped_across_reconnects_and_controls_stay_available() {
    let (logs, _capture) = crate::abandoned::capture::Logs::start();
    for detached_by in ["reply deadline", "connection closed"] {
        let server = Running::start(JsonlSocketConfig {
            request_timeout: if detached_by == "reply deadline" {
                Duration::from_millis(30)
            } else {
                Duration::from_secs(30)
            },
            max_abandoned_requests: 1,
            ..Default::default()
        })
        .await;
        let mut a = BufReader::new(UnixStream::connect(&server.path).await.unwrap());
        send(&mut a, json!({"op":"call","id":"hung","method":"hold"})).await;
        within_seconds(3, server.service.entered.notified()).await;
        if detached_by == "reply deadline" {
            assert_eq!(next(&mut a).await["outcome"], "outcome-unknown");
            let rejected = call(&mut a, "next", "echo").await;
            assert!(abandoned_rejection(&rejected), "{rejected}");
            // Cleanup controls keep their own lane and still dispatch.
            send(
                &mut a,
                json!({"op":"cancel","id":"control","request_id":"none"}),
            )
            .await;
            let control = next(&mut a).await;
            assert_eq!(control["id"], "control");
            assert_eq!(control["ok"], true, "{control}");
        }
        // Reconnecting does not reset the bound: the hung work outlives its owner.
        drop(a);
        let mut b = BufReader::new(UnixStream::connect(&server.path).await.unwrap());
        within_seconds(3, async {
            while !abandoned_rejection(&call(&mut b, "reconnected", "echo").await) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        server.service.release.notify_one();
        within_seconds(3, server.service.completed.notified()).await;
        until_calls_dispatch(&mut b).await;
        assert_eq!(
            call(&mut b, "after", "echo").await["response"]["live"],
            true
        );
        assert_eq!(
            logs.matching(&["work continues detached", "request=hung", detached_by])
                .len(),
            1,
            "{detached_by}"
        );
        drop(b);
        server.finish().await;
    }
    assert_eq!(
        logs.matching(&["INFO", "completed after its reply", "operation=hold"])
            .len(),
        2
    );
}

// Teardown used to await disconnected() without a deadline while holding the
// connection slot, so one stuck cleanup could lock clients out.
#[tokio::test(flavor = "current_thread")]
async fn slow_disconnect_cleanup_releases_the_connection_slot() {
    let (logs, _capture) = crate::abandoned::capture::Logs::start();
    let server = Running::start(JsonlSocketConfig {
        max_connections: 1,
        disconnect_timeout: Duration::from_millis(50),
        ..Default::default()
    })
    .await;
    server.service.hang_disconnect.store(true, Ordering::SeqCst);
    let mut a = BufReader::new(UnixStream::connect(&server.path).await.unwrap());
    assert_eq!(
        call(&mut a, "first", "echo").await["response"]["live"],
        true
    );
    drop(a);
    // The single slot frees although cleanup is still running; until then the
    // listener closes surplus connections without a reply.
    let mut b = within_seconds(3, async {
        loop {
            let mut stream = BufReader::new(UnixStream::connect(&server.path).await.unwrap());
            // A refused connection may already be closed: tolerate EPIPE.
            let request = format!("{}\n", json!({"op":"call","id":"second","method":"echo"}));
            let _ = stream.get_mut().write_all(request.as_bytes()).await;
            let mut line = String::new();
            if stream.read_line(&mut line).await.unwrap_or(0) > 0 {
                assert_eq!(
                    serde_json::from_str::<Value>(&line).unwrap()["id"],
                    "second"
                );
                break stream;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert_eq!(server.service.disconnects.load(Ordering::SeqCst), 0);
    assert_eq!(
        logs.matching(&["work continues detached", "disconnect cleanup deadline"])
            .len(),
        1
    );
    // The detached cleanup still finishes its owner-scoped work.
    server
        .service
        .hang_disconnect
        .store(false, Ordering::SeqCst);
    server.service.release_disconnect.notify_waiters();
    until(|| server.service.disconnects.load(Ordering::SeqCst) == 1).await;
    assert_eq!(call(&mut b, "third", "echo").await["id"], "third");
    drop(b);
    server.finish().await;
}

// A timed-out operation's early events used to stay buffered forever and the
// next early event retired the whole session. Its late reply now releases them.
#[tokio::test]
async fn late_reply_of_abandoned_work_releases_its_early_events() {
    let server = Running::start(JsonlSocketConfig {
        request_timeout: Duration::from_millis(30),
        pending_event_limit: 1,
        max_abandoned_requests: 1,
        ..Default::default()
    })
    .await;
    let mut a = BufReader::new(UnixStream::connect(&server.path).await.unwrap());
    send(&mut a, json!({"op":"call","id":"op","method":"hold-op"})).await;
    within_seconds(3, server.service.entered.notified()).await;
    // Its early event fills the one-entry buffer; the reply never comes.
    assert_eq!(next(&mut a).await["outcome"], "outcome-unknown");
    server.service.release.notify_one();
    until_calls_dispatch(&mut a).await;
    // A new subscription's early event needs the buffer slot.
    send(
        &mut a,
        json!({"op":"subscribe","id":"sub","streams":["test.changed"]}),
    )
    .await;
    let ack = next(&mut a).await;
    assert_eq!(ack["id"], "sub", "{ack}");
    let id = ack["response"]["data"]["subscription"]["id"].clone();
    let event = next(&mut a).await;
    assert_eq!(event["kind"], "event", "{event}");
    assert_eq!(event["event"]["subscription_id"], id);
    assert_eq!(server.service.disconnects.load(Ordering::SeqCst), 0);
    drop(a);
    server.finish().await;
}
