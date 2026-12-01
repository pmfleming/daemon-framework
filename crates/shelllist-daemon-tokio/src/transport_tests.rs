//! Isolated real-bus tests; never change the process session-bus environment.
use futures::StreamExt;
use serde_json::json;
use shelllist_daemon_core::{ApiIdentity, ClientRoute, Correlation, DaemonEndpoint, RouteKind};
use std::{
    io::{BufRead, BufReader},
    process::{Child, Command, Stdio},
    time::Duration,
};

/// Bound successful test operations; expected expiries use timeout directly.
pub(crate) async fn within_seconds<T>(
    seconds: u64,
    future: impl std::future::Future<Output = T>,
) -> T {
    tokio::time::timeout(Duration::from_secs(seconds), future)
        .await
        .expect("test operation exceeded its deadline")
}

/// Deliberately repeat local IDs across consumers to exercise route isolation.
pub(crate) fn route(consumer: &str, generation: u64, kind: RouteKind) -> ClientRoute {
    ClientRoute {
        consumer_id: consumer.into(),
        local_id: "same-local-id".into(),
        generation,
        kind,
    }
}

pub(crate) struct Bus {
    child: Child,
    address: String,
}
impl Bus {
    pub(crate) fn start() -> Self {
        let mut child = Command::new("dbus-daemon")
            // The mandatory Nix compatibility gate has no host /etc/session.conf.
            // Use a private test policy with no host service-activation paths.
            .args([
                "--config-file",
                concat!(env!("CARGO_MANIFEST_DIR"), "/tests/session.conf"),
                "--nofork",
                "--print-address=1",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("dbus-daemon is required for transport tests");
        let mut address = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut address)
            .unwrap();
        Self {
            child,
            address: address.trim().into(),
        }
    }
    pub(crate) async fn connection(&self) -> zbus::Connection {
        zbus::connection::Builder::address(self.address.as_str())
            .build()
            .await
            .unwrap()
    }
}
impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test]
async fn owner_monitors_isolate_buses_and_report_owner_loss_and_bus_failure() {
    let first = Bus::start();
    let second = Bus::start();
    let server_a = first.connection().await;
    let server_b = second.connection().await;
    let caller_a = first.connection().await;
    let caller_b = second.connection().await;
    let owner = caller_a.unique_name().unwrap().to_string();
    assert_eq!(owner, caller_b.unique_name().unwrap().as_str());
    let monitor_a = crate::OwnerLossMonitor::new(server_a);
    let monitor_b = crate::OwnerLossMonitor::new(server_b);
    // Establish both match rules before disconnecting either caller.
    let _a = monitor_a.subscribe().await.unwrap();
    let mut losses = monitor_b.subscribe().await.unwrap();
    caller_a.close().await.unwrap();
    within_seconds(2, monitor_a.wait(&owner)).await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(30), monitor_b.wait(&owner))
            .await
            .is_err()
    );
    caller_b.close().await.unwrap();
    within_seconds(2, monitor_b.wait(&owner)).await.unwrap();
    assert_eq!(losses.recv().await.unwrap(), owner);
    drop(second);
    assert_eq!(
        within_seconds(2, losses.recv()).await,
        Err(crate::OwnerLossError::Stopped)
    );
}

#[tokio::test]
async fn shared_emission_preserves_wire_shape_and_directed_delivery() {
    let bus = Bus::start();
    let server = bus.connection().await;
    let caller = bus.connection().await;
    let other = bus.connection().await;
    server.request_name("org.shelllist.Test").await.unwrap();
    let destination = server.unique_name().unwrap().as_str();
    let client = crate::JsonDbusClient::new(
        caller.clone(),
        DaemonEndpoint::new("test", "org.shelllist.Test", "/test", "org.shelllist.Test"),
    );
    let other_proxy = zbus::Proxy::new(&other, destination, "/test", "org.shelllist.Test")
        .await
        .unwrap();
    let mut received = client.events().await.unwrap();
    drop(client); // The signal stream owns its connection, not a borrowed proxy.
    let mut unrelated = other_proxy.receive_signal("Event").await.unwrap();
    let emitter = zbus::object_server::SignalEmitter::new(&server, "/test")
        .unwrap()
        .set_destination(caller.unique_name().unwrap().clone().into());
    crate::emit_event_body(
        &emitter,
        "org.shelllist.Test",
        ApiIdentity::new("test-api", 2),
        "test.changed",
        "changed",
        Correlation::Subscription("sub-1"),
        shelllist_daemon_core::wire::EventBody::data(json!({ "revision": 7 })),
    )
    .await
    .unwrap();
    let message = within_seconds(2, received.next()).await.unwrap();
    let body = message.body();
    let (stream, event): (String, &str) = body.deserialize().unwrap();
    assert_eq!(stream, "test.changed");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(event).unwrap(),
        json!({
            "protocol": "test-api", "version": 2, "stream": "test.changed", "event": "changed", "subscription_id": "sub-1", "data": { "revision": 7 }
        })
    );
    // A shared envelope sends the same signal text as its value event.
    let data = json!({ "revision": 8, "label": "é \"q\"" });
    let value = shelllist_daemon_core::wire::Event::new(
        ApiIdentity::new("test-api", 2),
        "test.changed",
        "changed",
        Correlation::Subscription("sub-1"),
        data.clone(),
    )
    .into_value()
    .unwrap();
    let event = shelllist_daemon_core::wire::SharedEvent::new(
        ApiIdentity::new("test-api", 2),
        "test.changed",
        "changed",
        Correlation::Subscription("sub-1"),
        serde_json::value::RawValue::from_string(data.to_string())
            .unwrap()
            .into(),
    );
    let emitter = crate::EventEmitter::from(emitter);
    emitter
        .emit("org.shelllist.Test", "test.changed", value.clone())
        .await
        .unwrap();
    emitter
        .emit_shared(
            "org.shelllist.Test",
            event.clone(),
            crate::EventCorrelation::subscription(&event),
        )
        .await
        .unwrap();
    let mut texts = Vec::new();
    for _ in 0..2 {
        let message = within_seconds(2, received.next()).await.unwrap();
        let (stream, event): (String, String) = message.body().deserialize().unwrap();
        assert_eq!(stream, "test.changed");
        texts.push(event);
    }
    assert_eq!(texts[0], value.to_string());
    assert_eq!(texts[1], texts[0]);
    assert!(
        tokio::time::timeout(Duration::from_millis(30), unrelated.next())
            .await
            .is_err()
    );
}
