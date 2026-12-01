//! Same-user JSONL ingress. Domain dispatch and admission stay in the daemon.
use crate::{
    CorrelationPolicy,
    abandoned::{AbandonedWork, DetachOnDrop, WorkTicket, run_reporting},
    jsonl::{
        RequestSlots, cancellation_succeeded, input::Frames, parse_frame, release_settled,
        response_command,
    },
    output_actor::{EventCorrelation, OutputCommand, OutputHandle, spawn_output_actor_with_writer},
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json, value::RawValue};
use shelllist_daemon_core::{
    ClientMessage, ClientRequest, DEFAULT_JSONL_REQUEST_BYTES, MAX_JSONL_REQUEST_BYTES,
    wire::SharedEvent,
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
/// Teardown waits `JsonlSocketConfig::disconnect_timeout` for it, then frees
/// the connection slot while the cleanup finishes detached.
/// Do not use D-Bus owner monitoring for these non-D-Bus identities.
///
/// Daemons whose core already speaks the D-Bus string protocol implement
/// [`TextJsonlService`] instead and serve it through [`TextService`].
pub trait LocalJsonlService: Send + Sync + 'static {
    /// `params` is the client's JSON text (`null` when absent), unparsed.
    /// Return `JsonPayload::Encoded` when the reply already is JSON text; the
    /// socket then writes it verbatim instead of encoding a value tree.
    fn call(
        &self,
        session: &SocketSession,
        method: &str,
        params: &RawValue,
    ) -> impl Future<Output = Result<JsonPayload>> + Send;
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

impl JsonPayload {
    /// Reply text a daemon already encoded. It is written into the reply line
    /// verbatim, so it is checked to be one JSON value (a scan that builds no
    /// value tree) rather than trusted to keep the line well-formed.
    pub fn encoded(text: String) -> Result<Self> {
        Ok(Self::Encoded(
            RawValue::from_string(text).context("daemon reply is not one JSON value")?,
        ))
    }
}

impl From<Value> for JsonPayload {
    fn from(value: Value) -> Self {
        Self::Value(value)
    }
}

/// The common daemon shape: a service core that speaks the D-Bus string
/// protocol, taking `params_json` and answering with JSON text. Serve it
/// through [`TextService`]: parameters arrive as the client sent them and
/// call replies are written as the daemon encoded them, with no value tree in
/// between. The contract of [`LocalJsonlService`] applies unchanged.
pub trait TextJsonlService: Send + Sync + 'static {
    fn call(
        &self,
        session: &SocketSession,
        method: &str,
        params_json: &str,
    ) -> impl Future<Output = Result<String>> + Send;
    fn subscribe(
        &self,
        session: &SocketSession,
        streams: Vec<String>,
    ) -> impl Future<Output = Result<String>> + Send;
    fn cancel(
        &self,
        session: &SocketSession,
        id: &str,
    ) -> impl Future<Output = Result<String>> + Send;
    fn disconnected(&self, session: &SocketSession) -> impl Future<Output = ()> + Send;
}

/// Serves a [`TextJsonlService`] on a socket.
pub struct TextService<S>(pub S);

impl<S: TextJsonlService> LocalJsonlService for TextService<S> {
    async fn call(
        &self,
        session: &SocketSession,
        method: &str,
        params: &RawValue,
    ) -> Result<JsonPayload> {
        JsonPayload::encoded(self.0.call(session, method, params.get()).await?)
    }
    // Subscription and cancellation replies are small, and the socket reads
    // them (subscription IDs, cancellation outcomes), so they become values.
    async fn subscribe(&self, session: &SocketSession, streams: Vec<String>) -> Result<Value> {
        let reply = self.0.subscribe(session, streams).await?;
        serde_json::from_str(&reply).context("decode daemon subscription reply")
    }
    async fn cancel(&self, session: &SocketSession, id: &str) -> Result<Value> {
        let reply = self.0.cancel(session, id).await?;
        serde_json::from_str(&reply).context("decode daemon cancellation reply")
    }
    async fn disconnected(&self, session: &SocketSession) {
        self.0.disconnected(session).await;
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
    /// Write an event whose envelope data was encoded once and may be shared
    /// by many sessions. The producer states its correlation; the event is
    /// never parsed. Buffering, suppression and expiry match `emit`.
    pub async fn emit_shared(
        &self,
        event: SharedEvent,
        correlation: EventCorrelation,
    ) -> Result<()> {
        ensure!(!self.is_closed(), "socket session closed");
        self.output
            .send(OutputCommand::SharedEvent { event, correlation })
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
    /// Work whose reply waiter gave up (deadline or connection teardown) but
    /// which is still running, across all connections of one listener.
    /// While this many are live, new calls are rejected before dispatch, so
    /// a hung backend cannot gather tasks across reconnects. Control
    /// requests (subscribe, cancel, release) stay available.
    pub max_abandoned_requests: usize,
    /// How long connection teardown waits for `LocalJsonlService::disconnected`
    /// before it releases the connection slot. The cleanup itself keeps
    /// running and is counted as abandoned work.
    pub disconnect_timeout: Duration,
    /// Events that arrive before their request's reply are held at most this
    /// long. Older ones belong to a reply that ended as `outcome-unknown`
    /// and are dropped. Must exceed `request_timeout`.
    pub pending_event_max_age: Duration,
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
            max_abandoned_requests: 64,
            disconnect_timeout: Duration::from_secs(10),
            pending_event_max_age: crate::output_actor::DEFAULT_PENDING_EVENT_AGE,
        }
    }
}
impl JsonlSocketConfig {
    fn validate(&self) -> Result<()> {
        ensure!(
            self.max_connections > 0
                && self.max_in_flight_requests > 0
                && self.output_capacity > 0
                && self.max_abandoned_requests > 0,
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
            !self.request_timeout.is_zero()
                && !self.write_timeout.is_zero()
                && !self.disconnect_timeout.is_zero(),
            "socket deadlines must be positive"
        );
        // A shorter age would drop events whose reply is still coming.
        ensure!(
            self.pending_event_max_age > self.request_timeout,
            "pending event age must exceed the request deadline"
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
        let shared = Accepting {
            capacity: Arc::new(Semaphore::new(config.max_connections)),
            abandoned: AbandonedWork::new(config.max_abandoned_requests),
            stopping: watch::channel(false).0,
            service,
            policy,
            config,
        };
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
                accepted = self.listener.accept() => match accepted {
                    Ok((stream, _)) => {
                        accept_backoff = ACCEPT_BACKOFF_INITIAL;
                        shared.spawn(stream, self.uid, &mut connections);
                    }
                    // Running out of descriptors or memory is temporary; retiring
                    // the listener would take the whole daemon down with it.
                    Err(error) if transient_accept_error(&error) => {
                        tracing::warn!(%error, backoff_ms = crate::abandoned::millis(accept_backoff), "socket accept failed; retrying");
                        tokio::select! {
                            biased;
                            () = &mut shutdown => break Ok(()),
                            () = tokio::time::sleep(accept_backoff) => {}
                        }
                        accept_backoff = (accept_backoff * 2).min(ACCEPT_BACKOFF_MAXIMUM);
                    }
                    Err(error) => break Err(error.into()),
                }
            }
        };
        shared.stopping.send_replace(true);
        while connections.join_next().await.is_some() {}
        result
    }
}

/// Listener-wide state that every accepted connection shares.
struct Accepting<S, P> {
    service: Arc<S>,
    policy: P,
    config: JsonlSocketConfig,
    capacity: Arc<Semaphore>,
    abandoned: Arc<AbandonedWork>,
    stopping: watch::Sender<bool>,
}

impl<S: LocalJsonlService, P: CorrelationPolicy + Clone> Accepting<S, P> {
    fn spawn(&self, stream: UnixStream, uid: u32, connections: &mut JoinSet<()>) {
        // Check credentials before reading a byte, even in a private directory.
        if stream.peer_cred().ok().map(|c| c.uid()) != Some(uid) {
            return;
        }
        let Ok(permit) = self.capacity.clone().try_acquire_owned() else {
            tracing::warn!(
                limit = self.config.max_connections,
                "rejecting socket connection: connection limit reached"
            );
            return;
        };
        let connection = connection(
            stream,
            self.service.clone(),
            self.policy.clone(),
            self.config.clone(),
            self.abandoned.clone(),
            self.stopping.subscribe(),
        );
        connections.spawn(async move {
            let _permit = permit;
            if let Err(error) = connection.await {
                tracing::warn!(error = %format_args!("{error:#}"), "JSONL socket connection closed on error");
            }
        });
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
    abandoned: Arc<AbandonedWork>,
    mut stop: watch::Receiver<bool>,
) -> Result<()> {
    let (reader, writer) = stream.into_split();
    let writer =
        writer::DeadlineWriter::new(writer, config.maximum_response_bytes, config.write_timeout);
    let (output, mut output_task) = spawn_output_actor_with_writer(
        policy,
        config.output_capacity,
        config.pending_event_limit,
        config.pending_event_max_age,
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
    let limits = RequestLimits {
        budget: config.request_timeout,
        disconnect_timeout: config.disconnect_timeout,
        abandoned: abandoned.clone(),
    };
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
            submit(&mut calls, &slots, &limits, &service, &session, message).await?;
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
    // Close the lifetime before cleanup. Abort reply waiters, not accepted work;
    // their waiter guards record work that is still running as abandoned.
    session.close();
    calls.shutdown().await;
    guard.session = None;
    bounded_disconnect(service, session, config.disconnect_timeout, abandoned).await;
    output_task.abort();
    if !output_task.is_finished() {
        let _ = output_task.await;
    }
    result
}

/// Spawn an admitted request, or reject it before dispatch.
async fn submit<S: LocalJsonlService>(
    calls: &mut JoinSet<()>,
    slots: &RequestSlots,
    limits: &RequestLimits,
    service: &Arc<S>,
    session: &SocketSession,
    message: ClientMessage,
) -> Result<()> {
    match admit(slots, &limits.abandoned, &message.request) {
        Ok(permit) => {
            calls.spawn(execute_request(
                service.clone(),
                session.clone(),
                message,
                permit,
                limits.clone(),
            ));
            Ok(())
        }
        Err(reason) => {
            session
                .output
                .send(OutputCommand::RequestError {
                    id: request_id(&message.request).to_owned(),
                    route: message.route,
                    outcome: "rejected-before-dispatch",
                    message: reason,
                })
                .await
        }
    }
}

/// Per-connection request limits that every reply waiter needs.
#[derive(Clone)]
struct RequestLimits {
    budget: Duration,
    disconnect_timeout: Duration,
    abandoned: Arc<AbandonedWork>,
}

/// Connection slots bound a live client. Abandoned work outlives its
/// connection, so it is bounded across the listener instead: a backend that
/// never answers stops receiving calls rather than gathering tasks.
fn admit(
    slots: &RequestSlots,
    abandoned: &AbandonedWork,
    request: &ClientRequest,
) -> std::result::Result<OwnedSemaphorePermit, String> {
    if matches!(request, ClientRequest::Call { .. })
        && let Some(saturation) = abandoned.saturation()
    {
        tracing::debug!(
            request = request_id(request),
            abandoned = saturation.count,
            oldest_operation = %saturation.oldest_operation,
            oldest_owner = %saturation.oldest_owner,
            oldest_age_ms = saturation.oldest_age_ms,
            "rejecting socket call: abandoned work limit reached"
        );
        return Err(format!(
            "{} earlier socket requests are still running without a reply (oldest: {} for {} ms); request was not dispatched",
            saturation.count, saturation.oldest_operation, saturation.oldest_age_ms
        ));
    }
    slots
        .acquire(request)
        .map_err(|_| "socket request capacity exceeded; request was not dispatched".to_owned())
}

/// Releases the connection slot after `disconnect_timeout`, while a slow
/// owner cleanup keeps running as abandoned work instead of being cut short.
async fn bounded_disconnect<S: LocalJsonlService>(
    service: Arc<S>,
    session: SocketSession,
    timeout: Duration,
    abandoned: Arc<AbandonedWork>,
) {
    let owner = session.owner.clone();
    let ticket = WorkTicket::new(
        "socket disconnect",
        "disconnected",
        "-",
        owner.clone(),
        Some(abandoned),
    );
    let work_ticket = ticket.clone();
    let mut cleanup = tokio::spawn(async move {
        let (result, _settled) = run_reporting(&work_ticket, "socket disconnect", async {
            service.disconnected(&session).await;
            Ok(())
        })
        .await;
        result
    });
    match tokio::time::timeout(timeout, &mut cleanup).await {
        Ok(Ok(Ok(()))) => {}
        Ok(Ok(Err(error))) => {
            tracing::warn!(%owner, error = %format_args!("{error:#}"), "socket disconnect cleanup failed");
        }
        Ok(Err(error)) => tracing::warn!(%owner, %error, "socket disconnect cleanup task failed"),
        Err(_) => {
            ticket.detach("disconnect cleanup deadline");
        }
    }
}

/// A dispatched reply and the request ID a successful Cancel retired.
type DispatchReply = (JsonPayload, Option<String>);

// A reply waiter may end while accepted work keeps its admission and lifetime.
async fn execute_request<S: LocalJsonlService>(
    service: Arc<S>,
    session: SocketSession,
    message: ClientMessage,
    permit: OwnedSemaphorePermit,
    limits: RequestLimits,
) {
    let ClientMessage { request, route } = message;
    let id = request_id(&request).to_owned();
    let control = !matches!(request, ClientRequest::Call { .. });
    let operation = request_operation(&request);
    // Admission covers the work AND its undelivered reply: a client that keeps
    // sending while reading slowly must hit the in-flight limit, not grow a
    // backlog of finished replies waiting for output space.
    let permit = Arc::new(permit);
    // Only Release reads routing metadata during dispatch. Keep the original
    // address with the waiter so success and timeout replies remain addressed.
    let work_route = route
        .as_ref()
        .filter(|_| matches!(request, ClientRequest::Release { .. }))
        .cloned();
    let ticket = WorkTicket::new(
        "socket request",
        operation.as_str(),
        id.as_str(),
        session.owner.clone(),
        Some(limits.abandoned.clone()),
    );
    let budget = limits.budget;
    // Dropping a JoinHandle detaches; it never claims effects rolled back.
    let mut work = tokio::spawn(run_accepted(
        service,
        session.clone(),
        request,
        work_route,
        ticket.clone(),
        permit.clone(),
        limits,
    ));
    // Connection teardown aborts this waiter; the guard records live work.
    let _detach = DetachOnDrop {
        ticket: ticket.clone(),
        work: work.abort_handle(),
        reason: "connection closed",
    };
    let joined = match tokio::time::timeout(budget, &mut work).await {
        Ok(joined) => Some(joined),
        // The work finished between the deadline and detaching: use its reply.
        Err(_) if !ticket.detach("reply deadline") => Some((&mut work).await),
        Err(_) => None,
    };
    let command = match waited_outcome(joined) {
        Ok((JsonPayload::Value(value), cancelled)) => {
            response_command(id, Ok(value), cancelled, route)
        }
        Ok((JsonPayload::Encoded(response), _)) => OutputCommand::EncodedResponse {
            id,
            response,
            route,
        },
        Err(reason) => {
            report_unavailable(&session, &id, &operation, control, budget, reason);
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

/// Accepted work: dispatches under its own admission, and answers `None` when
/// the waiter detached and nobody waits for the reply any more.
async fn run_accepted<S: LocalJsonlService>(
    service: Arc<S>,
    session: SocketSession,
    request: ClientRequest,
    route: Option<shelllist_daemon_core::ClientRoute>,
    ticket: WorkTicket,
    permit: Arc<OwnedSemaphorePermit>,
    limits: RequestLimits,
) -> Option<Result<DispatchReply>> {
    let _permit = permit;
    let (result, settled) = run_reporting(
        &ticket,
        "socket request",
        dispatch(service.as_ref(), &session, request, route),
    )
    .await;
    let result = if settled.was_detached() {
        // It still names the ID that early events of this work carry: let the
        // writer drop those.
        if let Ok((payload, _)) = result
            && !session.output.is_closed()
        {
            let _ = session.output.send(OutputCommand::Abandoned(payload)).await;
        }
        None
    } else {
        Some(result)
    };
    drop(settled);
    if session.is_closed() {
        bounded_disconnect(
            service,
            session,
            limits.disconnect_timeout,
            limits.abandoned,
        )
        .await;
    }
    result
}

/// The reply, or why it is unavailable; `None` when detaching already logged
/// the deadline with the work's age.
fn waited_outcome(
    joined: Option<std::result::Result<Option<Result<DispatchReply>>, tokio::task::JoinError>>,
) -> std::result::Result<DispatchReply, Option<String>> {
    match joined {
        Some(Ok(Some(Ok(reply)))) => Ok(reply),
        Some(Ok(Some(Err(error)))) => Err(Some(format!("{error:#}"))),
        Some(Ok(None)) => Err(Some("reply abandoned".to_owned())),
        Some(Err(error)) => Err(Some(format!("request task failed: {error}"))),
        None => Err(None),
    }
}

/// Log why a reply is unavailable and retire the session after a failed
/// control request. `reason` is `None` when detaching already logged it.
fn report_unavailable(
    session: &SocketSession,
    id: &str,
    operation: &str,
    control: bool,
    budget: Duration,
    reason: Option<String>,
) {
    if control {
        // Owner loss is the only cleanup that cannot itself fail, so an
        // unknown control outcome retires the session. Say why.
        let reason = reason.unwrap_or_else(|| format!("no reply within {}ms", budget.as_millis()));
        tracing::warn!(request = %id, %operation, owner = session.owner(), %reason, "closing socket session after a failed control request");
        session.close();
    } else if let Some(reason) = reason {
        // The client only learns the outcome is unknown; keep the cause.
        tracing::warn!(request = %id, %operation, owner = session.owner(), %reason, "socket request reply unavailable");
    }
}

fn request_operation(request: &ClientRequest) -> String {
    match request {
        ClientRequest::Call { method, .. } => method.clone(),
        ClientRequest::Subscribe { .. } => "subscribe".into(),
        ClientRequest::Cancel { .. } => "cancel".into(),
        ClientRequest::Release { .. } => "release".into(),
        ClientRequest::Shutdown { .. } => "shutdown".into(),
    }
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
            return Ok((service.call(session, &method, &params).await?, None));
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
