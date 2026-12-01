use std::collections::{HashMap, HashSet, VecDeque};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, value::RawValue};
use std::borrow::Cow;
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use shelllist_daemon_core::{
    ClientRoute, addressed_message, event_message, protocol_error_message, response_error_message,
    response_message, shutdown_message, transport_error_message,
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

#[derive(Debug, Clone, Copy, Default)]
pub struct BasicCorrelation;

impl CorrelationPolicy for BasicCorrelation {
    /// Same result as the default `response_id` (no operations, only
    /// `/data/subscription/id`), without building a value tree.
    fn encoded_response_id(&self, response: &RawValue) -> Option<TrackedId> {
        #[derive(Deserialize)]
        struct Probe<'a> {
            #[serde(borrow)]
            data: Option<ProbeData<'a>>,
        }
        #[derive(Deserialize)]
        struct ProbeData<'a> {
            #[serde(borrow)]
            subscription: Option<ProbeSubscription<'a>>,
        }
        #[derive(Deserialize)]
        struct ProbeSubscription<'a> {
            #[serde(borrow)]
            id: Option<Cow<'a, str>>,
        }
        let probe: Probe<'_> = serde_json::from_str(response.get()).ok()?;
        Some(TrackedId {
            id: probe.data?.subscription?.id?.into_owned(),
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
    ProtocolError(String),
    TransportError(String),
    ResetCorrelation,
    Shutdown(String),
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
        let sender = if matches!(command, OutputCommand::Event { .. }) {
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
    pending_events: VecDeque<(String, String, Value)>,
    suppressed_ids: HashSet<String>,
    suppressed_order: VecDeque<String>,
    pending_limit: usize,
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
        }
    }

    fn activate(
        &mut self,
        tracked: Option<TrackedId>,
        route: Option<ClientRoute>,
    ) -> VecDeque<(String, String, Value)> {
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

    fn accept_event(
        &mut self,
        id: Option<String>,
        stream: String,
        event: Value,
    ) -> Result<Option<Value>> {
        Ok(match id {
            Some(id) if self.suppressed_ids.contains(&id) => None,
            Some(id) if !self.active_ids.contains_key(&id) => {
                self.buffer(id, stream, event)?;
                None
            }
            id => Some(self.event_message(&stream, event, id)),
        })
    }

    fn buffer(&mut self, id: String, stream: String, event: Value) -> Result<()> {
        // A lost initial baseline or final operation event may have no later
        // revision to reveal the loss. Retire the transport, never silently evict.
        ensure!(
            self.pending_events.len() < self.pending_limit,
            "pre-acknowledgement event capacity exhausted; reconnect and reconcile state"
        );
        self.pending_events.push_back((id, stream, event));
        Ok(())
    }

    fn take_pending(&mut self, id: &str) -> VecDeque<(String, String, Value)> {
        let (matching, retained) = std::mem::take(&mut self.pending_events)
            .into_iter()
            .partition(|(event_id, _, _)| event_id == id);
        self.pending_events = retained;
        matching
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
        self.pending_events
            .retain(|(event_id, _, _)| event_id != &id);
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

    fn event_message(&mut self, stream: &str, event: Value, id: Option<String>) -> Value {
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
        message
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
        OutputState::new(policy, pending_limit),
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
            match state.accept_event(id, stream, event) {
                Ok(message) => message,
                Err(error) => {
                    // The retained stdio bridge must also notify an idle
                    // frontend immediately, not wait for another request.
                    emit_line(writer, &transport_error_message(format!("{error:#}"))).await?;
                    return Err(error);
                }
            }
        }
        OutputCommand::ProtocolError(error) => Some(protocol_error_message(error)),
        OutputCommand::TransportError(error) => Some(transport_error_message(error)),
        OutputCommand::ResetCorrelation => {
            state.reset_correlation();
            None
        }
        OutputCommand::Shutdown(id) => Some(shutdown_message(&id)),
    };
    if let Some(message) = message {
        emit_line(writer, &message).await?;
    }
    Ok(())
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
    for (id, stream, event) in pending {
        if let Some(message) = state.accept_event(Some(id), stream, event)? {
            emit_line(writer, &message).await?;
        }
    }
    Ok(())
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
    for (id, stream, event) in pending {
        if let Some(message) = state.accept_event(Some(id), stream, event)? {
            emit_line(writer, &message).await?;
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
            let (handle, task) = spawn_output_actor_with_writer(BasicCorrelation, 8, 8, writer);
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
mod tests {
    use anyhow::Result;
    use serde_json::{Value, json};
    use tokio::io::{AsyncReadExt, duplex};
    use tokio::sync::mpsc;

    use super::{BasicCorrelation, OutputCommand, OutputState, run_output_actor};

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
