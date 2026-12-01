//! Accepted work whose reply waiter gave up while the work kept running.
//!
//! Effects are never aborted to meet a reply deadline, so a hung backend
//! leaves its tasks alive after the client was told the outcome is unknown.
//! A ticket makes that state visible: it is logged when the waiter detaches,
//! again when the work finally ends (with its outcome and duration), and an
//! optional registry counts it so ingress can stop feeding a backend that
//! never answers.
use std::{
    collections::HashMap,
    fmt::Display,
    panic::AssertUnwindSafe,
    sync::{Arc, Mutex},
};

use anyhow::anyhow;
use futures::FutureExt;
use tokio::{task::AbortHandle, time::Instant};

struct Entry {
    operation: Arc<str>,
    owner: Arc<str>,
    started: Instant,
}

#[derive(Default)]
struct Entries {
    next: u64,
    live: HashMap<u64, Entry>,
}

/// Detached work shared by every connection of one listener.
pub(crate) struct AbandonedWork {
    limit: usize,
    entries: Mutex<Entries>,
}

/// Why new calls are refused while abandoned work is at its limit.
pub(crate) struct Saturation {
    pub count: usize,
    pub oldest_operation: Arc<str>,
    pub oldest_owner: Arc<str>,
    pub oldest_age_ms: u64,
}

impl AbandonedWork {
    pub(crate) fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            limit,
            entries: Mutex::default(),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Entries> {
        self.entries.lock().unwrap_or_else(|p| p.into_inner())
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.lock().live.len()
    }

    /// `Some` while the limit is reached; callers reject new calls before dispatch.
    pub(crate) fn saturation(&self) -> Option<Saturation> {
        let entries = self.lock();
        if entries.live.len() < self.limit {
            return None;
        }
        let oldest = entries.live.values().min_by_key(|entry| entry.started)?;
        Some(Saturation {
            count: entries.live.len(),
            oldest_operation: oldest.operation.clone(),
            oldest_owner: oldest.owner.clone(),
            oldest_age_ms: millis(oldest.started.elapsed()),
        })
    }

    fn insert(&self, entry: Entry) -> (u64, usize) {
        let mut entries = self.lock();
        let key = entries.next;
        entries.next += 1;
        entries.live.insert(key, entry);
        let count = entries.live.len();
        if count == self.limit {
            tracing::warn!(
                limit = self.limit,
                "abandoned socket work reached its limit; new calls are rejected until it drains"
            );
        }
        (key, count)
    }

    fn remove(&self, key: u64) -> usize {
        let mut entries = self.lock();
        if entries.live.remove(&key).is_some() && entries.live.len() + 1 == self.limit {
            tracing::info!(
                limit = self.limit,
                "abandoned socket work drained below its limit; accepting calls again"
            );
        }
        entries.live.len()
    }
}

enum State {
    Attached,
    Detached { key: Option<u64>, at: Instant },
    Finished,
}

struct Inner {
    context: &'static str,
    operation: Arc<str>,
    request: Arc<str>,
    owner: Arc<str>,
    started: Instant,
    registry: Option<Arc<AbandonedWork>>,
    state: Mutex<State>,
}

/// Shared by one reply waiter and the work it spawned.
#[derive(Clone)]
pub(crate) struct WorkTicket(Arc<Inner>);

/// How detached work ended, for its completion log.
pub(crate) enum WorkOutcome<'a> {
    Succeeded,
    Failed(&'a dyn Display),
    Panicked(&'a str),
}

impl WorkTicket {
    pub(crate) fn new(
        context: &'static str,
        operation: impl Into<Arc<str>>,
        request: impl Into<Arc<str>>,
        owner: impl Into<Arc<str>>,
        registry: Option<Arc<AbandonedWork>>,
    ) -> Self {
        Self(Arc::new(Inner {
            context,
            operation: operation.into(),
            request: request.into(),
            owner: owner.into(),
            started: Instant::now(),
            registry,
            state: Mutex::new(State::Attached),
        }))
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The waiter stops waiting while the work keeps running. Returns false
    /// when the work already finished, so its result can still be used.
    pub(crate) fn detach(&self, reason: &'static str) -> bool {
        let mut state = self.state();
        if !matches!(*state, State::Attached) {
            return matches!(*state, State::Detached { .. });
        }
        let inner = &self.0;
        let (key, abandoned) = inner.registry.as_ref().map_or((None, None), |registry| {
            let (key, count) = registry.insert(Entry {
                operation: inner.operation.clone(),
                owner: inner.owner.clone(),
                started: inner.started,
            });
            (Some(key), Some(count))
        });
        *state = State::Detached {
            key,
            at: Instant::now(),
        };
        tracing::warn!(
            context = inner.context,
            request = %inner.request,
            operation = %inner.operation,
            owner = %inner.owner,
            age_ms = millis(inner.started.elapsed()),
            abandoned,
            reason,
            "reply waiter gave up; work continues detached"
        );
        true
    }

    /// The work ended. Logs only when its waiter had already detached. The
    /// returned guard keeps the registry entry until it is dropped, so late
    /// cleanup the caller still performs is counted as part of the work.
    #[must_use]
    pub(crate) fn finish(&self, outcome: WorkOutcome<'_>) -> Settled {
        let previous = std::mem::replace(&mut *self.state(), State::Finished);
        let State::Detached { key, at } = previous else {
            return Settled {
                detached: false,
                key: None,
                registry: None,
            };
        };
        let inner = &self.0;
        let total_ms = millis(inner.started.elapsed());
        let detached_ms = millis(at.elapsed());
        let (request, operation, owner) = (&inner.request, &inner.operation, &inner.owner);
        let context = inner.context;
        match outcome {
            WorkOutcome::Succeeded => tracing::info!(
                context, request = %request, operation = %operation, owner = %owner,
                total_ms, detached_ms, "detached work completed after its reply was abandoned"
            ),
            WorkOutcome::Failed(error) => tracing::warn!(
                context, request = %request, operation = %operation, owner = %owner,
                total_ms, detached_ms, error = %format_args!("{error:#}"),
                "detached work failed after its reply was abandoned"
            ),
            WorkOutcome::Panicked(panic) => tracing::error!(
                context, request = %request, operation = %operation, owner = %owner,
                total_ms, detached_ms, panic, "detached work panicked after its reply was abandoned"
            ),
        }
        Settled {
            detached: true,
            key,
            registry: inner.registry.clone(),
        }
    }
}

/// Removes a finished ticket's registry entry when dropped.
pub(crate) struct Settled {
    detached: bool,
    key: Option<u64>,
    registry: Option<Arc<AbandonedWork>>,
}
impl Settled {
    pub(crate) fn was_detached(&self) -> bool {
        self.detached
    }
}
impl Drop for Settled {
    fn drop(&mut self) {
        if let (Some(key), Some(registry)) = (self.key, &self.registry) {
            registry.remove(key);
        }
    }
}

/// Detaches when the waiter is dropped while its work still runs, for
/// example when connection teardown aborts reply waiters.
pub(crate) struct DetachOnDrop {
    pub ticket: WorkTicket,
    pub work: AbortHandle,
    pub reason: &'static str,
}
impl Drop for DetachOnDrop {
    fn drop(&mut self) {
        if !self.work.is_finished() {
            self.ticket.detach(self.reason);
        }
    }
}

/// Like `catch_task`: a panic becomes an error. Also records on `ticket`
/// how the work ended.
pub(crate) async fn run_reporting<T>(
    ticket: &WorkTicket,
    name: &'static str,
    future: impl Future<Output = anyhow::Result<T>>,
) -> (anyhow::Result<T>, Settled) {
    match AssertUnwindSafe(future).catch_unwind().await {
        Ok(Ok(value)) => (Ok(value), ticket.finish(WorkOutcome::Succeeded)),
        Ok(Err(error)) => {
            let settled = ticket.finish(WorkOutcome::Failed(&error));
            (Err(error), settled)
        }
        Err(payload) => {
            let panic = panic_message(payload.as_ref());
            let settled = ticket.finish(WorkOutcome::Panicked(panic));
            (Err(anyhow!("{name} panicked: {panic}")), settled)
        }
    }
}

pub(crate) fn panic_message(payload: &(dyn std::any::Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("non-string panic")
}

pub(crate) fn millis(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Records this thread's tracing events, for tests on a current-thread runtime.
#[cfg(test)]
pub(crate) mod capture {
    use std::{
        fmt::Write,
        sync::{Arc, Mutex},
    };
    use tracing::{Event, Metadata, field, span, subscriber::DefaultGuard};

    #[derive(Clone, Default)]
    pub(crate) struct Logs(Arc<Mutex<Vec<String>>>);

    impl Logs {
        /// Captures until the guard is dropped.
        pub(crate) fn start() -> (Self, DefaultGuard) {
            let logs = Self::default();
            let guard = tracing::subscriber::set_default(logs.clone());
            (logs, guard)
        }

        /// Records containing every fragment, as "message field=value ...".
        pub(crate) fn matching(&self, fragments: &[&str]) -> Vec<String> {
            self.0
                .lock()
                .unwrap()
                .iter()
                .filter(|line| fragments.iter().all(|fragment| line.contains(fragment)))
                .cloned()
                .collect()
        }
    }

    struct Line(String);
    impl field::Visit for Line {
        fn record_debug(&mut self, field: &field::Field, value: &dyn std::fmt::Debug) {
            if field.name() == "message" {
                let _ = write!(self.0, "{value:?} ");
            } else {
                let _ = write!(self.0, "{}={value:?} ", field.name());
            }
        }
    }

    impl tracing::Subscriber for Logs {
        fn enabled(&self, _: &Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
            span::Id::from_u64(1)
        }
        fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
        fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
        fn event(&self, event: &Event<'_>) {
            let mut line = Line(format!("{} ", event.metadata().level()));
            event.record(&mut line);
            self.0.lock().unwrap().push(line.0);
        }
        fn enter(&self, _: &span::Id) {}
        fn exit(&self, _: &span::Id) {}
    }
}

#[cfg(test)]
mod tests {
    use super::{AbandonedWork, DetachOnDrop, WorkOutcome, WorkTicket, capture::Logs};
    use std::time::Duration;

    fn ticket(registry: &std::sync::Arc<AbandonedWork>, request: &str) -> WorkTicket {
        WorkTicket::new("test", "hold", request, "owner", Some(registry.clone()))
    }

    #[tokio::test(start_paused = true)]
    async fn only_detached_work_is_counted_until_it_settles() {
        let (logs, _capture) = Logs::start();
        let registry = AbandonedWork::new(2);
        let attached = ticket(&registry, "attached");
        assert!(!attached.finish(WorkOutcome::Succeeded).was_detached());
        assert!(!attached.detach("late"), "finished work never detaches");
        assert_eq!(registry.len(), 0);

        let first = ticket(&registry, "first");
        tokio::time::advance(Duration::from_secs(5)).await;
        let second = ticket(&registry, "second");
        assert!(first.detach("deadline"));
        assert!(first.detach("again"), "detaching twice keeps one entry");
        assert!(registry.saturation().is_none());
        let running = tokio::spawn(std::future::pending::<()>());
        drop(DetachOnDrop {
            ticket: second.clone(),
            work: running.abort_handle(),
            reason: "connection closed",
        });
        running.abort();
        let saturation = registry.saturation().expect("limit reached");
        assert_eq!(saturation.count, 2);
        assert_eq!(saturation.oldest_age_ms, 5_000);

        let settled = first.finish(WorkOutcome::Failed(&"backend error"));
        assert!(settled.was_detached());
        assert_eq!(registry.len(), 2, "late cleanup still counts");
        drop(settled);
        assert_eq!(registry.len(), 1);
        drop(second.finish(WorkOutcome::Succeeded));
        assert_eq!(registry.len(), 0);

        // Each detach and each late end is logged once, with age and outcome.
        let detached = logs.matching(&["WARN", "work continues detached"]);
        assert_eq!(detached.len(), 2, "{detached:?}");
        assert!(detached[0].contains("request=first") && detached[0].contains("age_ms=5000"));
        assert!(detached[1].contains("reason=\"connection closed\""));
        assert_eq!(
            logs.matching(&["WARN", "failed after its reply", "backend error"])
                .len(),
            1
        );
        assert_eq!(
            logs.matching(&["INFO", "completed after its reply", "request=second"])
                .len(),
            1
        );
        // The attached ticket finished silently.
        assert_eq!(logs.matching(&["after its reply"]).len(), 2);
        assert_eq!(logs.matching(&["reached its limit"]).len(), 1);
        assert_eq!(logs.matching(&["drained below its limit"]).len(), 1);
    }

    #[tokio::test]
    async fn detached_panics_settle_their_entry_and_become_errors() {
        let (logs, _capture) = Logs::start();
        let registry = AbandonedWork::new(1);
        let ticket = ticket(&registry, "panics");
        let work_ticket = ticket.clone();
        let (go, wait) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            let (result, settled) = super::run_reporting(&work_ticket, "test work", async {
                let _ = wait.await;
                if true {
                    panic!("injected");
                }
                Ok(())
            })
            .await;
            (result.unwrap_err().to_string(), settled.was_detached())
        });
        assert!(ticket.detach("deadline"));
        assert_eq!(registry.len(), 1);
        go.send(()).unwrap();
        let (error, detached) = task.await.unwrap();
        assert_eq!(error, "test work panicked: injected");
        assert!(detached);
        assert_eq!(
            logs.matching(&["ERROR", "panicked after its reply", "injected"])
                .len(),
            1
        );
        assert_eq!(registry.len(), 0);
        // A finished waiter guard never records work that already ended.
        let done = tokio::spawn(async {});
        let handle = done.abort_handle();
        done.await.unwrap();
        let ended = super::WorkTicket::new("test", "done", "done", "owner", Some(registry.clone()));
        drop(DetachOnDrop {
            ticket: ended,
            work: handle,
            reason: "connection closed",
        });
        assert_eq!(registry.len(), 0);
    }
}
