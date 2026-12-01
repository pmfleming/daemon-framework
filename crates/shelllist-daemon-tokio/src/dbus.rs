use anyhow::{Context, Result};
use serde_json::Value;
use zbus::{message::Header, object_server::SignalEmitter};

use shelllist_daemon_core::DaemonEndpoint;

#[cfg(test)]
#[path = "dbus_tests.rs"]
mod tests;

#[derive(Clone)]
pub struct JsonDbusClient {
    connection: zbus::Connection,
    endpoint: DaemonEndpoint,
}

impl JsonDbusClient {
    #[must_use]
    pub const fn new(connection: zbus::Connection, endpoint: DaemonEndpoint) -> Self {
        Self {
            connection,
            endpoint,
        }
    }

    pub async fn session(endpoint: DaemonEndpoint) -> Result<Self> {
        // The bridge owns the 30s request deadline. zbus has no default
        // method timeout; 60s is only a backstop, so it never preempts that
        // deadline and erases timeout/outcome-unknown semantics.
        let connection = zbus::connection::Builder::session()
            .method_timeout(std::time::Duration::from_secs(60))
            .build()
            .await
            .context("connect to session D-Bus")?;
        Ok(Self::new(connection, endpoint))
    }

    pub fn connection(&self) -> &zbus::Connection {
        &self.connection
    }

    async fn proxy(&self) -> Result<zbus::Proxy<'_>> {
        zbus::Proxy::new(
            &self.connection,
            self.endpoint.bus_name,
            self.endpoint.object_path,
            self.endpoint.interface,
        )
        .await
        .with_context(|| format!("create {} proxy", self.endpoint.executable))
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Value> {
        let params_json = serde_json::to_string(&params).context("encode call parameters")?;
        self.call_json(method, &params_json).await
    }

    /// `call` with parameters that already are JSON text.
    pub async fn call_json(&self, method: &str, params_json: &str) -> Result<Value> {
        let proxy = self.proxy().await?;
        let response: String = proxy
            .call("Call", &(method, params_json))
            .await
            .with_context(|| format!("call {}", self.endpoint.executable))?;
        serde_json::from_str(&response).context("decode daemon call response")
    }

    pub async fn subscribe(&self, streams: Vec<String>) -> Result<Value> {
        let proxy = self.proxy().await?;
        let response: String = proxy
            .call("Subscribe", &(streams,))
            .await
            .with_context(|| format!("subscribe to {}", self.endpoint.executable))?;
        serde_json::from_str(&response).context("decode daemon subscription response")
    }

    pub async fn cancel_json(&self, request_id: &str) -> Result<Value> {
        let proxy = self.proxy().await?;
        let response: String = proxy
            .call("Cancel", &(request_id,))
            .await
            .with_context(|| format!("cancel {} request", self.endpoint.executable))?;
        serde_json::from_str(&response).context("decode daemon cancellation response")
    }

    pub(crate) async fn events(&self) -> Result<zbus::proxy::SignalStream<'static>> {
        self.proxy()
            .await?
            .receive_signal("Event")
            .await
            .context("receive daemon events")
    }

    pub(crate) async fn watch_replacement(&self) -> Result<()> {
        crate::owner::wait_for_name_replacement(&self.connection, self.endpoint.bus_name).await
    }
}

#[must_use]
pub fn directed_emitter(
    emitter: &SignalEmitter<'_>,
    header: &Header<'_>,
) -> SignalEmitter<'static> {
    match header.sender() {
        Some(sender) => emitter.to_owned().set_destination(sender.to_owned().into()),
        None => emitter.to_owned(),
    }
}
