//! Same-user JSONL ingress. Domain dispatch and admission stay in the daemon.
use crate::{
    CorrelationPolicy,
    jsonl::{
        RequestSlots, cancellation_succeeded, input::Frames, parse_frame, release_settled,
        response_command,
    },
    output_actor::{OutputCommand, OutputHandle, spawn_output_actor_with_writer},
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json, value::RawValue};
use shelllist_daemon_core::{
    ClientMessage, ClientRequest, DEFAULT_JSONL_REQUEST_BYTES, MAX_JSONL_REQUEST_BYTES,
};
use std::{
    future::Future,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::BufReader,
    net::UnixStream,
    sync::{OwnedSemaphorePermit, Semaphore, watch},
    task::JoinSet,
};

mod path;
mod writer;
pub use path::JsonlListener;

/// Implement using the SAME service boundary/coordinators as the D-Bus interface.
/// A connection is a distinct server-minted owner; never derive ownership from JSON.
/// `disconnected` must be idempotent and owner-scoped. It is also called after late
/// accepted work finishes, so a lost acknowledgement cannot leak an operation.
/// Do not use D-Bus owner monitoring for these non-D-Bus identities.
pub trait LocalJsonlService: Send + Sync + 'static {
    fn call(
        &self,
        session: &SocketSession,
        method: &str,
        params: Value,
    ) -> impl Future<Output = Result<Value>> + Send;
    /// Override when the daemon already holds its reply as JSON text. The
    /// socket then writes that text verbatim instead of parsing it into a
    /// `Value` and encoding it again on the connection's output task.
    fn call_encoded(
        &self,
        session: &SocketSession,
        method: &str,
        params: Value,
    ) -> impl Future<Output = Result<JsonPayload>> + Send {
        async move {
            self.call(session, method, params)
                .await
                .map(JsonPayload::Value)
        }
    }
    fn subscribe(
        &self,
        session: &SocketSession,
        streams: Vec<String>,
    ) -> impl Future<Output = Result<Value>> + Send;
    fn cancel(
        &self,
        session: &SocketSession,
        id: &str,
    ) -> impl Future<Output = Result<Value>> + Send;
    fn disconnected(&self, session: &SocketSession) -> impl Future<Output = ()> + Send;
}

/// A reply either as a value tree or as JSON text the daemon already encoded.
pub enum JsonPayload {
    Value(Value),
    Encoded(Box<RawValue>),
}

impl From<Value> for JsonPayload {
    fn from(value: Value) -> Self {
        Self::Value(value)
    }
}

#[derive(Clone)]
pub struct SocketSession {
    owner: Arc<str>,
    output: OutputHandle,
    closed: watch::Sender<bool>,
}
impl SocketSession {
    pub fn owner(&self) -> &str {
        &self.owner
    }
    pub fn is_closed(&self) -> bool {
        *self.closed.borrow()
    }
    /// Register subscription workers with OwnedTaskRegistry::spawn_until and this
    /// future. It also resolves when closure happened before the worker started.
    pub async fn closed(&self) {
        let _ = self.closed.subscribe().wait_for(|closed| *closed).await;
    }
    pub async fn emit(&self, stream: impl Into<String>, event: Value) -> Result<()> {
        ensure!(!self.is_closed(), "socket session closed");
        self.output
            .send(OutputCommand::Event {
                stream: stream.into(),
                event,
            })
            .await
    }
    /// Synchronous producers must not block a runtime worker on backpressure.
    /// Fail closed rather than silently drop an event or grow an unbounded queue.
    pub fn try_emit(&self, stream: impl Into<String>, event: Value) -> Result<()> {
        ensure!(!self.is_closed(), "socket session closed");
        let result = self.output.try_event(stream.into(), event);
        if let Err(error) = &result {
            tracing::warn!(owner = %self.owner, %error, "closing socket session: event queue saturated");
            self.close();
        }
        result
    }
    fn close(&self) {
        self.closed.send_replace(true);
    }
}

#[derive(Clone, Debug)]
pub struct JsonlSocketConfig {
    pub max_connections: usize,
    pub max_in_flight_requests: usize,
    pub maximum_request_bytes: usize,
    pub maximum_response_bytes: usize,
    pub output_capacity: usize,
    pub pending_event_limit: usize,
    pub request_timeout: Duration,
    pub write_timeout: Duration,
}
impl Default for JsonlSocketConfig {
    fn default() -> Self {
        Self {
            max_connections: 8,
            max_in_flight_requests: 64,
            maximum_request_bytes: DEFAULT_JSONL_REQUEST_BYTES,
            maximum_response_bytes: 32 * 1024 * 1024,
            output_capacity: 16,
            pending_event_limit: 32,
            request_timeout: Duration::from_secs(30),
            write_timeout: Duration::from_secs(5),
        }
    }
}
impl JsonlSocketConfig {
    fn validate(&self) -> Result<()> {
        ensure!(
            self.max_connections > 0 && self.max_in_flight_requests > 0 && self.output_capacity > 0,
            "socket capacities must be positive"
        );
        ensure!(
            (1..=MAX_JSONL_REQUEST_BYTES).contains(&self.maximum_request_bytes),
            "invalid request byte bound"
        );
        ensure!(
            (1..=64 * 1024 * 1024).contains(&self.maximum_response_bytes),
            "invalid response byte bound"
        );
        ensure!(
            !self.request_timeout.is_zero() && !self.write_timeout.is_zero(),
            "socket deadlines must be positive"
        );
        Ok(())
    }
}

impl JsonlListener {
    /// Bind only below an existing, private XDG_RUNTIME_DIR (or isolated test
    /// equivalent). Never chmod a caller's directory or unlink a live listener.
    pub async fn bind(runtime: &Path, name: &str) -> Result<Self> {
        path::bind(runtime, name).await
    }

    pub async fn serve<S, P>(
        self,
        service: Arc<S>,
        policy: P,
        config: JsonlSocketConfig,
        shutdown: impl Future<Output = ()>,
    ) -> Result<()>
    where
        S: LocalJsonlService,
        P: CorrelationPolicy + Clone,
    {
        config.validate()?;
        let capacity = Arc::new(Semaphore::new(config.max_connections));
        let (stopping, _) = watch::channel(false);
        let mut connections = JoinSet::new();
        let mut accept_backoff = ACCEPT_BACKOFF_INITIAL;
        tokio::pin!(shutdown);
        let result = loop {
            tokio::select! {
                biased;
                () = &mut shutdown => break Ok(()),
                Some(result) = connections.join_next(), if !connections.is_empty() => {
                    if let Err(error) = result { tracing::warn!(%error, "socket connection task failed"); }
                }
                accepted = self.listener.accept() => {
                    let (stream, _) = match accepted {
                        Ok(pair) => {
                            accept_backoff = ACCEPT_BACKOFF_INITIAL;
                            pair
                        }
                        // Running out of descriptors or memory is temporary; retiring
                        // the listener would take the whole daemon down with it.
                        Err(error) if transient_accept_error(&error) => {
                            tracing::warn!(%error, backoff_ms = accept_backoff.as_millis() as u64, "socket accept failed; retrying");
                            tokio::select! {
                                biased;
                                () = &mut shutdown => break Ok(()),
                                () = tokio::time::sleep(accept_backoff) => {}
                            }
                            accept_backoff = (accept_backoff * 2).min(ACCEPT_BACKOFF_MAXIMUM);
                            continue;
                        }
                        Err(error) => break Err(error.into()),
                    };
                    // Check credentials before reading a byte, even in a private directory.
                    if stream.peer_cred().ok().map(|c| c.uid()) != Some(self.uid) { continue; }
                    let Ok(permit) = capacity.clone().try_acquire_owned() else {
                        tracing::warn!(limit = config.max_connections, "rejecting socket connection: connection limit reached");
                        continue;
                    };
                    let (service, policy, config, stop) = (service.clone(), policy.clone(), config.clone(), stopping.subscribe());
                    connections.spawn(async move {
                        let _permit = permit;
                        if let Err(error) = connection(stream, service, policy, config, stop).await {
                            tracing::warn!(error = %format_args!("{error:#}"), "JSONL socket connection closed on error");
                        }
                    });
                }
            }
        };
        stopping.send_replace(true);
        while connections.join_next().await.is_some() {}
        result
    }
}

const ACCEPT_BACKOFF_INITIAL: Duration = Duration::from_millis(50);
const ACCEPT_BACKOFF_MAXIMUM: Duration = Duration::from_secs(1);

/// Errors that describe the moment (resources, an aborted peer), not the listener.
fn transient_accept_error(error: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    matches!(
        error.kind(),
        ErrorKind::ConnectionAborted
            | ErrorKind::ConnectionReset
            | ErrorKind::Interrupted
            | ErrorKind::WouldBlock
            | ErrorKind::OutOfMemory
    ) || matches!(
        error.raw_os_error(),
        Some(code) if [
            rustix::io::Errno::MFILE,
            rustix::io::Errno::NFILE,
            rustix::io::Errno::NOBUFS,
            rustix::io::Errno::NOMEM,
            rustix::io::Errno::PROTO,
        ]
        .iter()
        .any(|errno| errno.raw_os_error() == code)
    )
}

static NEXT_OWNER: AtomicU64 = AtomicU64::new(1);

fn new_owner() -> Result<Arc<str>> {
    // Persistent domain claims must not match a new connection after PID reuse.
    // Kernel entropy only; unavailable entropy rejects ingress, never falls back
    // to timestamps/PIDs. NONBLOCK also protects a single-worker executor.
    let mut bytes = [0u8; 16];
    let mut filled = 0;
    while filled < bytes.len() {
        let count =
            rustix::rand::getrandom(&mut bytes[filled..], rustix::rand::GetRandomFlags::NONBLOCK)
                .context("mint socket owner identity")?;
        ensure!(count > 0, "kernel returned no socket owner entropy");
        filled += count;
    }
    Ok(format!(
        "unix:{:032x}:{}",
        u128::from_le_bytes(bytes),
        NEXT_OWNER.fetch_add(1, Ordering::Relaxed)
    )
    .into())
}

struct DisconnectGuard<S: LocalJsonlService> {
    session: Option<SocketSession>,
    service: Arc<S>,
}
impl<S: LocalJsonlService> Drop for DisconnectGuard<S> {
    fn drop(&mut self) {
        if let Some(session) = self.session.take() {
            session.close();
            let service = self.service.clone();
            tokio::spawn(async move {
                service.disconnected(&session).await;
            });
        }
    }
}

async fn connection<S: LocalJsonlService, P: CorrelationPolicy>(
    stream: UnixStream,
    service: Arc<S>,
    policy: P,
    config: JsonlSocketConfig,
    mut stop: watch::Receiver<bool>,
) -> Result<()> {
    let (reader, writer) = stream.into_split();
    let writer =
        writer::DeadlineWriter::new(writer, config.maximum_response_bytes, config.write_timeout);
    let (output, mut output_task) = spawn_output_actor_with_writer(
        policy,
        config.output_capacity,
        config.pending_event_limit,
        writer,
    );
    let _writer_guard = crate::AbortOnDrop(output_task.abort_handle());
    let (closed, _) = watch::channel(false);
    let session = SocketSession {
        owner: new_owner()?,
        output,
        closed,
    };
    let mut guard = DisconnectGuard {
        session: Some(session.clone()),
        service: service.clone(),
    };
    let mut calls = JoinSet::new();
    let slots = RequestSlots::new(config.max_in_flight_requests);
    let mut frames = Frames::new(BufReader::new(reader), config.maximum_request_bytes);
    let reading = async {
        while let Some(frame) = frames.next().await? {
            let Some(message) =
                parse_frame(frame, &session.output, config.maximum_request_bytes).await?
            else {
                while calls.try_join_next().is_some() {}
                continue;
            };
            if let ClientRequest::Shutdown { id } = message.request {
                while calls.join_next().await.is_some() {}
                session.output.send(OutputCommand::Shutdown(id)).await?;
                let _ = session.output.active_ids().await; // ordered writer barrier
                return Ok::<_, anyhow::Error>(());
            }
            match slots.acquire(&message.request) {
                Ok(permit) => {
                    calls.spawn(execute_request(
                        service.clone(),
                        session.clone(),
                        message,
                        permit,
                        config.request_timeout,
                    ));
                }
                Err(_) => {
                    session
                        .output
                        .send(OutputCommand::RequestError {
                            id: request_id(&message.request).to_owned(),
                            route: message.route,
                            outcome: "rejected-before-dispatch",
                            message: "socket request capacity exceeded; request was not dispatched"
                                .into(),
                        })
                        .await?
                }
            }
            while calls.try_join_next().is_some() {}
        }
        Ok(())
    };
    let result = tokio::select! {
        result = reading => result,
        result = &mut output_task => result.context("join socket writer").and_then(|result| result),
        _ = stop.wait_for(|stop| *stop) => Ok(()),
        () = session.closed() => Ok(()),
    };
    // Close the lifetime before cleanup. Abort reply waiters, not accepted work.
    session.close();
    calls.shutdown().await;
    service.disconnected(&session).await;
    guard.session = None;
    output_task.abort();
    if !output_task.is_finished() {
        let _ = output_task.await;
    }
    result
}

// A reply waiter may end while accepted work keeps its admission and lifetime.
async fn execute_request<S: LocalJsonlService>(
    service: Arc<S>,
    session: SocketSession,
    message: ClientMessage,
    permit: OwnedSemaphorePermit,
    budget: Duration,
) {
    let ClientMessage { request, route } = message;
    let id = request_id(&request).to_owned();
    let control = !matches!(request, ClientRequest::Call { .. });
    let operation = match &request {
        ClientRequest::Call { method, .. } => method.clone(),
        ClientRequest::Subscribe { .. } => "subscribe".into(),
        ClientRequest::Cancel { .. } => "cancel".into(),
        ClientRequest::Release { .. } => "release".into(),
        ClientRequest::Shutdown { .. } => "shutdown".into(),
    };
    // Admission covers the work AND its undelivered reply: a client that keeps
    // sending while reading slowly must hit the in-flight limit, not grow a
    // backlog of finished replies waiting for output space.
    let permit = Arc::new(permit);
    let work_permit = permit.clone();
    let work_session = session.clone();
    // Only Release reads routing metadata during dispatch. Keep the original
    // address with the waiter so success and timeout replies remain addressed.
    let work_route = route
        .as_ref()
        .filter(|_| matches!(request, ClientRequest::Release { .. }))
        .cloned();
    // Dropping a JoinHandle detaches; it never claims effects rolled back.
    let mut work = tokio::spawn(async move {
        let _permit = work_permit;
        let result = crate::catch_task(
            "socket request",
            dispatch(service.as_ref(), &work_session, request, work_route),
        )
        .await;
        if work_session.is_closed() {
            service.disconnected(&work_session).await;
        }
        result
    });
    let outcome = match tokio::time::timeout(budget, &mut work).await {
        Ok(Ok(Ok(reply))) => Ok(reply),
        Ok(Ok(Err(error))) => Err(format!("{error:#}")),
        Ok(Err(error)) => Err(format!("request task failed: {error}")),
        Err(_) => Err(format!("no reply within {}ms", budget.as_millis())),
    };
    let command = match outcome {
        Ok((JsonPayload::Value(value), cancelled)) => {
            response_command(id, Ok(value), cancelled, route)
        }
        Ok((JsonPayload::Encoded(response), _)) => OutputCommand::EncodedResponse {
            id,
            response,
            route,
        },
        Err(reason) => {
            if control {
                // Owner loss is the only cleanup that cannot itself fail, so an
                // unknown control outcome retires the session. Say why.
                tracing::warn!(request = %id, %operation, owner = session.owner(), %reason, "closing socket session after a failed control request");
                session.close();
            } else {
                // The client only learns the outcome is unknown; keep the cause.
                tracing::warn!(request = %id, %operation, owner = session.owner(), %reason, "socket request reply unavailable");
            }
            OutputCommand::RequestError {
                id,
                route,
                outcome: "outcome-unknown",
                message: "socket request reply unavailable; reconcile state, never replay effects"
                    .into(),
            }
        }
    };
    let _ = session.output.send(command).await;
    drop(permit);
}

fn request_id(request: &ClientRequest) -> &str {
    match request {
        ClientRequest::Call { id, .. }
        | ClientRequest::Subscribe { id, .. }
        | ClientRequest::Cancel { id, .. }
        | ClientRequest::Release { id }
        | ClientRequest::Shutdown { id } => id,
    }
}
async fn dispatch<S: LocalJsonlService>(
    service: &S,
    session: &SocketSession,
    request: ClientRequest,
    route: Option<shelllist_daemon_core::ClientRoute>,
) -> Result<(JsonPayload, Option<String>)> {
    ensure!(!session.is_closed(), "connection closed before dispatch");
    let value = match request {
        ClientRequest::Call { method, params, .. } => {
            return Ok((service.call_encoded(session, &method, params).await?, None));
        }
        ClientRequest::Subscribe { streams, .. } => service.subscribe(session, streams).await?,
        ClientRequest::Cancel { request_id, .. } => {
            let response = service.cancel(session, &request_id).await?;
            let cancelled = cancellation_succeeded(&response).then_some(request_id);
            return Ok((response.into(), cancelled));
        }
        ClientRequest::Release { .. } => {
            let route = route.context("release requires routed dispatch")?;
            let ids = session.output.owned_ids(&route).await;
            let released = ids.len();
            for id in ids {
                let response = service.cancel(session, &id).await?;
                ensure!(
                    release_settled(&response),
                    "daemon rejected cancellation of {id}"
                );
                session.output.send(OutputCommand::Cancelled(id)).await?;
            }
            json!({ "released": released })
        }
        ClientRequest::Shutdown { .. } => json!({}),
    };
    Ok((value.into(), None))
}

#[cfg(test)]
mod tests;
