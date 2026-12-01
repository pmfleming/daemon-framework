use std::collections::{HashMap, HashSet, VecDeque};

use anyhow::{Context, Result, ensure};
use serde::Serialize;
use serde_json::{Value, value::RawValue};
use std::borrow::Cow;
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{Duration, Instant};

use shelllist_daemon_core::{
    ClientRoute, RouteKind, addressed_message, event_message, protocol_error_message,
    response_error_message, response_message, shutdown_message, transport_error_message,
    wire::SharedEvent,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackedKind {
    Operation,
    Subscription,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackedId {
    pub id: String,
    pub kind: TrackedKind,
}

pub trait CorrelationPolicy: Send + Sync + 'static {
    /// Return only operation IDs that domain policy considers trackable.
    /// Borrowing keeps allocation in the common response path, after selection.
    fn operation_id<'a>(&self, _response: &'a Value) -> Option<&'a str> {
        None
    }

    /// Operations take precedence over the standard subscription envelope.
    /// Override this for protocols with a different subscription shape.
    fn response_id(&self, response: &Value) -> Option<TrackedId> {
        let (id, kind) = match self.operation_id(response) {
            Some(id) => (id, TrackedKind::Operation),
            None => (
                response.pointer("/data/subscription/id")?.as_str()?,
                TrackedKind::Subscription,
            ),
        };
        Some(TrackedId {
            id: id.to_owned(),
            kind,
        })
    }

    /// Correlation for a reply the daemon already encoded. The default parses
    /// it once so every policy keeps its exact `response_id` semantics; a
    /// policy may override this with a cheaper borrowed probe.
    fn encoded_response_id(&self, response: &RawValue) -> Option<TrackedId> {
        serde_json::from_str::<Value>(response.get())
            .ok()
            .and_then(|value| self.response_id(&value))
    }

    /// Event identity is retained through buffering and terminal cleanup.
    fn event_id(&self, _stream: &str, event: &Value) -> Option<String> {
        event
            .get("subscription_id")
            .and_then(Value::as_str)
            .map(str::to_owned)
    }

    fn is_terminal(&self, _stream: &str, _event: &Value) -> bool {
        false
    }
}

/// Correlation of an event whose data is already encoded, stated by its
/// producer in place of `CorrelationPolicy::event_id`/`is_terminal`, which
/// would have to parse it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EventCorrelation {
    /// The subscription or operation the event belongs to. The event waits
    /// for that ID's reply, and is dropped once the ID was cancelled or ended.
    pub id: Option<String>,
    /// The event ends `id`: nothing after it is delivered for that ID.
    pub terminal: bool,
}

impl EventCorrelation {
    /// Tracked by the envelope's subscription, like `BasicCorrelation`.
    #[must_use]
    pub fn subscription(event: &SharedEvent) -> Self {
        Self {
            id: event.subscription_id().map(str::to_owned),
            terminal: false,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct BasicCorrelation;

impl CorrelationPolicy for BasicCorrelation {
    /// Same result as the default `response_id` (no operations, only
    /// `/data/subscription/id`), without building a value tree. Each level is
    /// read as a JSON object only, last duplicate key winning, exactly like
    /// `Value::pointer`: derived probe structs would also accept a JSON array
    /// positionally (`{"data":[{"id":"x"}]}`) and reject duplicate keys.
    fn encoded_response_id(&self, response: &RawValue) -> Option<TrackedId> {
        fn member<'a>(object: &'a RawValue, key: &str) -> Option<&'a RawValue> {
            serde_json::from_str::<HashMap<Cow<'a, str>, &'a RawValue>>(object.get())
                .ok()?
                .remove(key)
        }
        let subscription = member(member(response, "data")?, "subscription")?;
        let id = serde_json::from_str::<Cow<'_, str>>(member(subscription, "id")?.get()).ok()?;
        Some(TrackedId {
            id: id.into_owned(),
            kind: TrackedKind::Subscription,
        })
    }
}

pub(crate) enum OutputCommand {
    RequestError {
        id: String,
        outcome: &'static str,
        message: String,
        route: Option<ClientRoute>,
    },
    Response {
        id: String,
        result: std::result::Result<Value, String>,
        cancelled_request_id: Option<String>,
        route: Option<ClientRoute>,
    },
    /// A successful reply the daemon already encoded; written without re-encoding.
    EncodedResponse {
        id: String,
        response: Box<RawValue>,
        route: Option<ClientRoute>,
    },
    ActiveIds {
        owner: Option<(String, u64)>,
        reply: oneshot::Sender<Vec<String>>,
    },
    Cancelled(String),
    Event {
        stream: String,
        event: Value,
    },
    /// An event whose envelope data is encoded text, possibly shared with
    /// other sessions; spliced into this session's line without parsing.
    SharedEvent {
        event: SharedEvent,
        correlation: EventCorrelation,
    },
    ProtocolError(String),
    TransportError(String),
    ResetCorrelation,
    Shutdown(String),
    /// The reply of work whose waiter already answered `outcome-unknown`.
    /// Never written: it only names the ID whose early events are orphans.
    Abandoned(crate::JsonPayload),
}

/// Upper bound for holding an event until its request's reply arrives. A
/// reply comes within the request deadline or becomes `outcome-unknown`, so
/// older buffered events belong to replies that will never activate them.
pub(crate) const DEFAULT_PENDING_EVENT_AGE: Duration = Duration::from_secs(120);

/// An event as its producer handed it over.
enum EventPayload {
    Value(Value),
    Shared { event: SharedEvent, terminal: bool },
}

struct PendingEvent {
    id: String,
    stream: String,
    event: EventPayload,
    buffered: Instant,
}

#[derive(Clone)]
pub(crate) struct OutputHandle {
    priority_sender: mpsc::Sender<OutputCommand>,
    event_sender: mpsc::Sender<OutputCommand>,
}

impl OutputHandle {
    pub(crate) fn is_closed(&self) -> bool {
        self.priority_sender.is_closed()
    }

    pub(crate) async fn send(&self, command: OutputCommand) -> Result<()> {
        let sender = if matches!(
            command,
            OutputCommand::Event { .. } | OutputCommand::SharedEvent { .. }
        ) {
            &self.event_sender
        } else {
            &self.priority_sender
        };
        sender
            .send(command)
            .await
            .context("send daemon output command")
    }

    pub(crate) fn try_event(&self, stream: String, event: Value) -> Result<()> {
        self.event_sender
            .try_send(OutputCommand::Event { stream, event })
            .context("admit synchronous daemon event")
    }

    pub(crate) async fn owned_ids(&self, route: &ClientRoute) -> Vec<String> {
        self.query_ids(Some((route.consumer_id.clone(), route.generation)))
            .await
    }

    pub(crate) async fn active_ids(&self) -> Vec<String> {
        self.query_ids(None).await
    }

    async fn query_ids(&self, owner: Option<(String, u64)>) -> Vec<String> {
        let (reply, response) = oneshot::channel();
        // A failed send drops the reply sender, so the same receive handles closure.
        let _ = self.send(OutputCommand::ActiveIds { owner, reply }).await;
        response.await.unwrap_or_default()
    }
}

struct OutputState<P> {
    policy: P,
    // One entry per live operation/subscription; only subscriptions retain a route.
    // Ordinary request addresses live with their task/response, not this map.
    active_ids: HashMap<String, Option<ClientRoute>>,
    pending_events: VecDeque<PendingEvent>,
    suppressed_ids: HashSet<String>,
    suppressed_order: VecDeque<String>,
    pending_limit: usize,
    pending_max_age: Duration,
}

impl<P: CorrelationPolicy> OutputState<P> {
    fn new(policy: P, pending_limit: usize) -> Self {
        Self {
            policy,
            active_ids: HashMap::new(),
            pending_events: VecDeque::new(),
            suppressed_ids: HashSet::new(),
            suppressed_order: VecDeque::new(),
            pending_limit,
            pending_max_age: DEFAULT_PENDING_EVENT_AGE,
        }
    }

    fn with_max_age(mut self, pending_max_age: Duration) -> Self {
        self.pending_max_age = pending_max_age;
        self
    }

    fn activate(
        &mut self,
        tracked: Option<TrackedId>,
        route: Option<ClientRoute>,
    ) -> VecDeque<(String, String, EventPayload)> {
        let Some(tracked) = tracked else {
            return VecDeque::new();
        };
        if self.suppressed_ids.contains(&tracked.id) {
            return VecDeque::new();
        }
        let pending = self.take_pending(&tracked.id);
        let active_route = self.active_ids.entry(tracked.id).or_default();
        // A repeated response must not discard an already acknowledged route.
        if let Some(route) = route.filter(|_| tracked.kind == TrackedKind::Subscription) {
            *active_route = Some(route);
        }
        pending
    }

    /// The encoded line to write now, if the event is neither held for its
    /// reply nor suppressed.
    fn accept_event(
        &mut self,
        id: Option<String>,
        stream: String,
        event: EventPayload,
    ) -> Result<Option<Vec<u8>>> {
        Ok(match id {
            Some(id) if self.suppressed_ids.contains(&id) => None,
            Some(id) if !self.active_ids.contains_key(&id) => {
                self.buffer(id, stream, event)?;
                None
            }
            id => Some(self.event_message(&stream, event, id)?),
        })
    }

    fn buffer(&mut self, id: String, stream: String, event: EventPayload) -> Result<()> {
        let now = Instant::now();
        self.evict_orphans(now);
        // A lost initial baseline or final operation event may have no later
        // revision to reveal the loss. Retire the transport, never silently
        // evict an event whose reply may still come.
        ensure!(
            self.pending_events.len() < self.pending_limit,
            "pre-acknowledgement event capacity exhausted; reconnect and reconcile state"
        );
        self.pending_events.push_back(PendingEvent {
            id,
            stream,
            event,
            buffered: now,
        });
        Ok(())
    }

    /// Events older than any reply that could still activate them were
    /// emitted by work whose request already ended as `outcome-unknown`
    /// (or whose reply named no ID). Drop them and suppress their ID, so a
    /// detached operation cannot fill the buffer and retire the transport.
    fn evict_orphans(&mut self, now: Instant) {
        while let Some(oldest) = self.pending_events.front() {
            let age = now.saturating_duration_since(oldest.buffered);
            if age < self.pending_max_age {
                return;
            }
            let (id, stream) = (oldest.id.clone(), oldest.stream.clone());
            let before = self.pending_events.len();
            self.cancelled(id.clone());
            tracing::warn!(
                id = %id,
                %stream,
                dropped = before - self.pending_events.len(),
                age_ms = u64::try_from(age.as_millis()).unwrap_or(u64::MAX),
                "dropping orphaned pre-acknowledgement events; their reply never arrived"
            );
        }
    }

    /// The late reply of abandoned work names the ID its early events carry.
    fn abandoned(&mut self, tracked: Option<TrackedId>) {
        // Another reply may already have activated the same ID; leave it.
        if let Some(tracked) = tracked.filter(|tracked| !self.active_ids.contains_key(&tracked.id))
        {
            self.cancelled(tracked.id);
        }
    }

    fn take_pending(&mut self, id: &str) -> VecDeque<(String, String, EventPayload)> {
        let (matching, retained): (VecDeque<_>, _) = std::mem::take(&mut self.pending_events)
            .into_iter()
            .partition(|pending| pending.id == id);
        self.pending_events = retained;
        matching
            .into_iter()
            .map(|pending| (pending.id, pending.stream, pending.event))
            .collect()
    }

    fn suppress(&mut self, id: String) {
        if self.pending_limit == 0 || !self.suppressed_ids.insert(id.clone()) {
            return;
        }
        if self.suppressed_order.len() >= self.pending_limit
            && let Some(oldest) = self.suppressed_order.pop_front()
        {
            self.suppressed_ids.remove(&oldest);
        }
        self.suppressed_order.push_back(id);
    }

    fn cancelled(&mut self, id: String) {
        self.active_ids.remove(&id);
        self.pending_events.retain(|pending| pending.id != id);
        self.suppress(id);
    }

    fn active_ids(&self) -> Vec<String> {
        let mut ids = self.active_ids.keys().cloned().collect::<Vec<_>>();
        ids.sort();
        ids
    }

    fn owned_ids(&self, consumer_id: &str, generation: u64) -> Vec<String> {
        self.active_ids
            .iter()
            .filter(|(_, route)| {
                route.as_ref().is_some_and(|route| {
                    route.consumer_id == consumer_id && route.generation == generation
                })
            })
            .map(|(id, _)| id.clone())
            .collect()
    }

    fn event_message(
        &mut self,
        stream: &str,
        event: EventPayload,
        id: Option<String>,
    ) -> Result<Vec<u8>> {
        let mut bytes = match event {
            EventPayload::Value(event) => {
                let terminal = id.filter(|_| self.policy.is_terminal(stream, &event));
                // Subscription ownership is independent of domain operation correlation.
                let route = event
                    .get("subscription_id")
                    .and_then(Value::as_str)
                    .and_then(|id| self.active_ids.get(id)?.as_ref());
                let message = addressed_message(event_message(stream, event), route);
                if let Some(id) = terminal {
                    self.cancelled(id);
                }
                serde_json::to_vec(&message)
            }
            EventPayload::Shared { event, terminal } => {
                let terminal = id.filter(|_| terminal);
                let route = event
                    .subscription_id()
                    .and_then(|id| self.active_ids.get(id)?.as_ref());
                let line = serde_json::to_vec(&SharedEventLine {
                    event: &event,
                    kind: "event",
                    route: route.map(SortedRoute),
                    stream,
                });
                if let Some(id) = terminal {
                    self.cancelled(id);
                }
                line
            }
        }
        .context("serialize daemon JSON line")?;
        bytes.push(b'\n');
        Ok(bytes)
    }

    fn reset_correlation(&mut self) {
        self.active_ids.clear();
        self.pending_events.clear();
        self.suppressed_ids.clear();
        self.suppressed_order.clear();
    }
}

#[must_use]
pub(crate) fn spawn_output_actor_with_writer<P, W>(
    policy: P,
    capacity: usize,
    pending_limit: usize,
    pending_max_age: Duration,
    writer: W,
) -> (OutputHandle, JoinHandle<Result<()>>)
where
    P: CorrelationPolicy,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (priority_sender, priority_receiver) = mpsc::channel(capacity);
    let (event_sender, event_receiver) = mpsc::channel(capacity);
    let handle = OutputHandle {
        priority_sender,
        event_sender,
    };
    let task = tokio::spawn(run_output_actor(
        priority_receiver,
        event_receiver,
        writer,
        OutputState::new(policy, pending_limit).with_max_age(pending_max_age),
    ));
    (handle, task)
}

async fn run_output_actor<P, W>(
    mut priority_commands: mpsc::Receiver<OutputCommand>,
    mut events: mpsc::Receiver<OutputCommand>,
    mut writer: W,
    mut state: OutputState<P>,
) -> Result<()>
where
    P: CorrelationPolicy,
    W: AsyncWrite + Unpin,
{
    loop {
        let command = tokio::select! {
            biased;
            Some(command) = priority_commands.recv() => command,
            Some(command) = events.recv() => command,
            else => return Ok(()),
        };
        emit_command(&mut writer, &mut state, command).await?;
    }
}

async fn emit_command<P, W>(
    writer: &mut W,
    state: &mut OutputState<P>,
    command: OutputCommand,
) -> Result<()>
where
    P: CorrelationPolicy,
    W: AsyncWrite + Unpin,
{
    let message = match command {
        OutputCommand::RequestError {
            id,
            outcome,
            message,
            route,
        } => {
            let mut message = response_error_message(&id, message);
            message["outcome"] = Value::from(outcome);
            Some(addressed_message(message, route.as_ref()))
        }
        OutputCommand::Response {
            id,
            result,
            cancelled_request_id,
            route,
        } => return emit_response(writer, state, id, result, cancelled_request_id, route).await,
        OutputCommand::EncodedResponse {
            id,
            response,
            route,
        } => return emit_encoded_response(writer, state, id, response, route).await,
        OutputCommand::ActiveIds { owner, reply } => {
            let ids = owner.as_ref().map_or_else(
                || state.active_ids(),
                |(consumer, generation)| state.owned_ids(consumer, *generation),
            );
            let _ = reply.send(ids);
            None
        }
        OutputCommand::Cancelled(id) => {
            state.cancelled(id);
            None
        }
        OutputCommand::Event { stream, event } => {
            let id = state.policy.event_id(&stream, &event);
            return accept_event(writer, state, id, stream, EventPayload::Value(event)).await;
        }
        OutputCommand::SharedEvent { event, correlation } => {
            let EventCorrelation { id, terminal } = correlation;
            let stream = event.stream().to_owned();
            let event = EventPayload::Shared { event, terminal };
            return accept_event(writer, state, id, stream, event).await;
        }
        OutputCommand::ProtocolError(error) => Some(protocol_error_message(error)),
        OutputCommand::TransportError(error) => Some(transport_error_message(error)),
        OutputCommand::ResetCorrelation => {
            state.reset_correlation();
            None
        }
        OutputCommand::Shutdown(id) => Some(shutdown_message(&id)),
        OutputCommand::Abandoned(response) => {
            let tracked = match &response {
                crate::JsonPayload::Value(value) => state.policy.response_id(value),
                crate::JsonPayload::Encoded(raw) => state.policy.encoded_response_id(raw),
            };
            state.abandoned(tracked);
            None
        }
    };
    if let Some(message) = message {
        emit_line(writer, &message).await?;
    }
    Ok(())
}

async fn accept_event<P, W>(
    writer: &mut W,
    state: &mut OutputState<P>,
    id: Option<String>,
    stream: String,
    event: EventPayload,
) -> Result<()>
where
    P: CorrelationPolicy,
    W: AsyncWrite + Unpin,
{
    match state.accept_event(id, stream, event) {
        Ok(Some(line)) => write_record(writer, &line).await,
        Ok(None) => Ok(()),
        Err(error) => {
            // The retained stdio bridge must also notify an idle
            // frontend immediately, not wait for another request.
            emit_line(writer, &transport_error_message(format!("{error:#}"))).await?;
            Err(error)
        }
    }
}

/// Same record as `addressed_message(event_message(..))` writes for a value
/// event: keys sorted, as a value tree writes them.
#[derive(Serialize)]
struct SharedEventLine<'a> {
    event: &'a SharedEvent,
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    route: Option<SortedRoute<'a>>,
    stream: &'a str,
}

/// A route with the key order `json!(route)` produces.
struct SortedRoute<'a>(&'a ClientRoute);

impl Serialize for SortedRoute<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let route = self.0;
        let mut map = serializer.serialize_map(Some(4))?;
        map.serialize_entry("consumerId", &route.consumer_id)?;
        map.serialize_entry("generation", &route.generation)?;
        map.serialize_entry::<_, RouteKind>("kind", &route.kind)?;
        map.serialize_entry("localId", &route.local_id)?;
        map.end()
    }
}

async fn emit_response<P, W>(
    writer: &mut W,
    state: &mut OutputState<P>,
    id: String,
    result: std::result::Result<Value, String>,
    cancelled_request_id: Option<String>,
    route: Option<ClientRoute>,
) -> Result<()>
where
    P: CorrelationPolicy,
    W: AsyncWrite + Unpin,
{
    if let Some(cancelled) = cancelled_request_id {
        state.cancelled(cancelled);
    }
    let (line, tracked) = match result {
        Ok(response) => {
            let tracked = state.policy.response_id(&response);
            (response_message(&id, response), tracked)
        }
        Err(error) => (response_error_message(&id, error), None),
    };
    let line = addressed_message(line, route.as_ref());
    let pending = state.activate(tracked, route);
    emit_line(writer, &line).await?;
    emit_released(writer, state, pending).await
}

/// Same envelope as `addressed_message(response_message(..))`, with the
/// daemon's encoded reply embedded verbatim.
#[derive(Serialize)]
struct EncodedResponseLine<'a> {
    kind: &'static str,
    id: &'a str,
    ok: bool,
    response: &'a RawValue,
    #[serde(skip_serializing_if = "Option::is_none")]
    route: Option<&'a ClientRoute>,
}

async fn emit_encoded_response<P, W>(
    writer: &mut W,
    state: &mut OutputState<P>,
    id: String,
    response: Box<RawValue>,
    route: Option<ClientRoute>,
) -> Result<()>
where
    P: CorrelationPolicy,
    W: AsyncWrite + Unpin,
{
    let tracked = state.policy.encoded_response_id(&response);
    let line = EncodedResponseLine {
        kind: "response",
        id: &id,
        ok: true,
        response: &response,
        route: route.as_ref(),
    };
    let mut bytes = serde_json::to_vec(&line).context("serialize daemon JSON line")?;
    drop(response);
    bytes.push(b'\n');
    let pending = state.activate(tracked, route);
    write_record(writer, &bytes).await?;
    emit_released(writer, state, pending).await
}

/// Write the events that waited for a reply that is now on the wire.
async fn emit_released<P, W>(
    writer: &mut W,
    state: &mut OutputState<P>,
    pending: VecDeque<(String, String, EventPayload)>,
) -> Result<()>
where
    P: CorrelationPolicy,
    W: AsyncWrite + Unpin,
{
    for (id, stream, event) in pending {
        if let Some(line) = state.accept_event(Some(id), stream, event)? {
            write_record(writer, &line).await?;
        }
    }
    Ok(())
}

async fn emit_line<W: AsyncWrite + Unpin>(writer: &mut W, value: &Value) -> Result<()> {
    let mut bytes = serde_json::to_vec(value).context("serialize daemon JSON line")?;
    bytes.push(b'\n');
    write_record(writer, &bytes).await
}

async fn write_record<W: AsyncWrite + Unpin>(writer: &mut W, bytes: &[u8]) -> Result<()> {
    writer
        .write_all(bytes)
        .await
        .context("write daemon JSON line")?;
    writer.flush().await.context("flush daemon JSON line")
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::{BasicCorrelation, OutputHandle, spawn_output_actor_with_writer};
    use anyhow::{Context, Result, ensure};
    use serde_json::Value;
    use tokio::{
        io::{AsyncBufReadExt, BufReader, DuplexStream, Lines, duplex},
        task::JoinHandle,
    };

    /// Small in-memory actor fixture; finish joins it and rejects unexpected output.
    pub(crate) struct Output {
        pub handle: OutputHandle,
        task: JoinHandle<Result<()>>,
        lines: Lines<BufReader<DuplexStream>>,
    }

    impl Output {
        pub fn new() -> Self {
            let (writer, reader) = duplex(8192);
            let (handle, task) = spawn_output_actor_with_writer(
                BasicCorrelation,
                8,
                8,
                super::DEFAULT_PENDING_EVENT_AGE,
                writer,
            );
            Self {
                handle,
                task,
                lines: BufReader::new(reader).lines(),
            }
        }

        pub async fn next(&mut self) -> Result<Value> {
            let line = self
                .lines
                .next_line()
                .await?
                .context("expected output record")?;
            Ok(serde_json::from_str(&line)?)
        }

        pub async fn finish(mut self) -> Result<()> {
            drop(self.handle);
            self.task.await??;
            ensure!(
                self.lines.next_line().await?.is_none(),
                "unexpected output record"
            );
            Ok(())
        }
    }
}

#[cfg(test)]
#[path = "routing_tests.rs"]
mod routing_tests;

#[cfg(test)]
#[path = "wire_golden_tests.rs"]
mod wire_golden_tests;

#[cfg(test)]
mod tests {
    use anyhow::Result;
    use serde_json::{Value, json};
    use tokio::io::{AsyncReadExt, duplex};
    use tokio::sync::mpsc;

    use super::{BasicCorrelation, OutputCommand, OutputState, emit_command, run_output_actor};
    use std::time::Duration;

    const AGE: Duration = Duration::from_secs(10);

    fn early(id: &str, revision: u64) -> OutputCommand {
        OutputCommand::Event {
            stream: "state".into(),
            event: json!({ "subscription_id": id, "revision": revision }),
        }
    }

    fn acknowledged(id: &str) -> OutputCommand {
        OutputCommand::Response {
            id: format!("request-{id}"),
            result: Ok(json!({ "data": { "subscription": { "id": id } } })),
            cancelled_request_id: None,
            route: None,
        }
    }

    fn lines(bytes: &[u8]) -> Vec<Value> {
        std::str::from_utf8(bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    // Work that ended as outcome-unknown can keep emitting under an ID no reply
    // will ever activate. Those events must age out, not retire the transport.
    #[tokio::test(start_paused = true)]
    async fn orphaned_early_events_age_out_instead_of_exhausting_the_buffer() -> Result<()> {
        let mut state = OutputState::new(BasicCorrelation, 2).with_max_age(AGE);
        let mut bytes = Vec::new();
        for revision in 1..=2 {
            emit_command(&mut bytes, &mut state, early("orphan", revision)).await?;
        }
        tokio::time::advance(AGE - Duration::from_millis(1)).await;
        // Still young: the buffer is full and the bound is enforced as before.
        assert!(
            emit_command(&mut bytes, &mut state, early("fresh", 1))
                .await
                .is_err()
        );
        let mut state = OutputState::new(BasicCorrelation, 2).with_max_age(AGE);
        let mut bytes = Vec::new();
        for revision in 1..=2 {
            emit_command(&mut bytes, &mut state, early("orphan", revision)).await?;
        }
        tokio::time::advance(AGE).await;
        emit_command(&mut bytes, &mut state, early("fresh", 1)).await?;
        // The orphan ID is suppressed: later events and even a late reply for
        // it deliver nothing, since its earlier events are already lost.
        emit_command(&mut bytes, &mut state, early("orphan", 3)).await?;
        emit_command(&mut bytes, &mut state, acknowledged("orphan")).await?;
        emit_command(&mut bytes, &mut state, acknowledged("fresh")).await?;
        let lines = lines(&bytes);
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert_eq!(lines[0]["id"], "request-orphan");
        assert_eq!(lines[1]["id"], "request-fresh");
        assert_eq!(lines[2]["event"]["subscription_id"], "fresh");
        assert_eq!(state.active_ids(), ["fresh"]);
        Ok(())
    }

    // The buffer exists for replies still on their way: within the age limit
    // every early event is delivered after its acknowledgement.
    #[tokio::test(start_paused = true)]
    async fn early_events_wait_for_a_slow_reply_within_the_age_limit() -> Result<()> {
        let mut state = OutputState::new(BasicCorrelation, 4).with_max_age(AGE);
        let mut bytes = Vec::new();
        emit_command(&mut bytes, &mut state, early("slow", 1)).await?;
        tokio::time::advance(AGE - Duration::from_millis(1)).await;
        // Another buffer write runs the eviction check without touching it.
        emit_command(&mut bytes, &mut state, early("slow", 2)).await?;
        emit_command(&mut bytes, &mut state, acknowledged("slow")).await?;
        let lines = lines(&bytes);
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert_eq!(lines[0]["kind"], "response");
        assert_eq!(lines[1]["event"]["revision"], 1);
        assert_eq!(lines[2]["event"]["revision"], 2);
        Ok(())
    }

    #[tokio::test]
    async fn late_reply_of_abandoned_work_releases_its_early_events() -> Result<()> {
        let mut state = OutputState::new(BasicCorrelation, 2);
        let mut bytes = Vec::new();
        emit_command(&mut bytes, &mut state, early("late-op", 1)).await?;
        emit_command(&mut bytes, &mut state, early("live", 1)).await?;
        emit_command(&mut bytes, &mut state, acknowledged("live")).await?;
        let abandoned = |id: &str| {
            OutputCommand::Abandoned(crate::JsonPayload::Value(
                json!({ "data": { "subscription": { "id": id } } }),
            ))
        };
        emit_command(&mut bytes, &mut state, abandoned("late-op")).await?;
        // An abandoned reply never overrides an ID another reply activated.
        emit_command(&mut bytes, &mut state, abandoned("live")).await?;
        // Freed capacity: two new early events fit; the late ID stays muted.
        emit_command(&mut bytes, &mut state, early("late-op", 2)).await?;
        emit_command(&mut bytes, &mut state, early("next", 1)).await?;
        emit_command(&mut bytes, &mut state, early("next", 2)).await?;
        emit_command(&mut bytes, &mut state, early("live", 2)).await?;
        let lines = lines(&bytes);
        assert_eq!(
            lines.len(),
            3,
            "abandoned replies are never written: {lines:?}"
        );
        assert_eq!(lines[0]["kind"], "response");
        assert_eq!(lines[1]["event"]["subscription_id"], "live");
        assert_eq!(lines[2]["event"]["revision"], 2);
        assert_eq!(state.active_ids(), ["live"]);
        Ok(())
    }

    #[tokio::test]
    async fn responses_overtake_queued_events() -> Result<()> {
        let (priority_sender, priority_receiver) = mpsc::channel(4);
        let (event_sender, event_receiver) = mpsc::channel(4);
        event_sender
            .send(OutputCommand::Event {
                stream: "things.changed".into(),
                event: json!({ "sequence": 1 }),
            })
            .await?;
        priority_sender
            .send(OutputCommand::Response {
                id: "status".into(),
                result: Ok(json!({ "ok": true })),
                cancelled_request_id: None,
                route: None,
            })
            .await?;
        drop(priority_sender);
        drop(event_sender);

        let (writer, mut reader) = duplex(4096);
        run_output_actor(
            priority_receiver,
            event_receiver,
            writer,
            OutputState::new(BasicCorrelation, 4),
        )
        .await?;
        let mut text = String::new();
        reader.read_to_string(&mut text).await?;
        let lines = text
            .lines()
            .map(serde_json::from_str::<Value>)
            .collect::<serde_json::Result<Vec<_>>>()?;

        assert_eq!(lines[0]["kind"], "response");
        assert_eq!(lines[1]["kind"], "event");
        Ok(())
    }
}
