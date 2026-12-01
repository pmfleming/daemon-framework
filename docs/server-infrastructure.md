# Server infrastructure and daemon policy

The framework owns concurrency and lifetime mechanics, not a universal daemon
class. Daemons retain their D-Bus interfaces, method dispatch, schemas, snapshots,
resource selection, error mappings and side effects. Existing event payloads and
cancellation return types are unchanged by this migration.

## Workers and resume detection

`TaskGroup` owns a generation of background workers. `abort()` closes its spawn
gate synchronously; `shutdown().await` also joins cancellation cleanup. Drop
aborts outstanding workers. Domain-specific graceful cleanup must run before
aborting workers that perform it. `spawn_named` logs task failures and preserves
panics as failed joins. `catch_task` is an explicit alternative for operations
that translate a panic into a domain failure result.

`ResumeDetector` combines a BOOTTIME/MONOTONIC offset with logind notifications,
rejects badly preempted samples and deduplicates delayed signals. `monitor_resumes`
publishes a generation with reconnecting logind and clock fallback, stopping when
there are no consumers. Bar keeps its logind power/lock policy and uses only the
detector; App uses both the detector and monitor. No wall-clock gap heuristics are
involved.

## Managed subscriptions and owner monitoring

One `OwnedTaskRegistry` belongs to one serving D-Bus connection. It lazily owns a
connection-scoped `OwnerLossMonitor`; there is no process-global bus singleton.
Use a new registry for a replacement connection or independent bus.

```rust,ignore
let id = subscriptions.next_id("subscription");
let monitor = subscriptions.owner_monitor(emitter.connection());
let watched = owner.to_string();
let stop = async move {
    if let Err(error) = monitor.wait(&watched).await {
        tracing::warn!(%error, "ending owned task because owner monitoring failed");
    }
};
subscriptions.spawn_until(
    id.clone(),
    Some(owner.to_string()),
    stop,
    forward_domain_events(receiver, emitter.clone(), id.clone()),
)?;
```

The registry admits before spawning, registers before polling the worker, and
removes registration on completion, cancellation, panic or owner loss. Cleanup
from an older task cannot remove a reused ID. The worker does not own the registry,
so registry drop can actually terminate it. `shutdown()` closes admission before
aborting and joining registered workers.

`TaskLimits` defaults to 256 total / 64 per owner; daemons can override both. A
missing owner is a separate internal owner bucket. Whether missing caller identity
is permitted remains daemon policy (Bluetooth and Clipboard reject it).

`spawn_until` takes the lifetime signal as `stop`: owner loss as above, or a
non-D-Bus signal. Ending on monitor failure is the caller's choice; the
registry does not broadcast a private event on failure or replay accepted work.

The old manual `insert`/`remove` task lifecycle has been replaced by managed spawn.
Callers should not retain a second registry or create their own start barrier.
Standalone waits use an explicit connection-scoped `OwnerLossMonitor::wait`.
The unused one-shot owner-watch wrappers and registry-wide `cancel_all`/
`cancel_owner` APIs have been removed. Use managed owner lifetimes,
`cancel_owned` for individual requests and `shutdown` to end a generation.

Actor-based servers can use `OwnerLossMonitor::subscribe`. `Lagged` requires
rechecking the actor's current owner set with `has_owner`; `Stopped` is a terminal
monitor error. NM reconciles on startup and lag, releases owned work on failure,
and retries the monitor. Subscription and operation cleanup remain NM policy.

## Filesystem persistence

`StagedFile::new` creates a complete, synced temporary file next to the destination.
`commit()` renames it and applies the configured directory durability barrier.
Drop removes only that object's temporary file. Name collisions retry without
removing someone else's file. `write_bytes_atomic` performs both steps, and
`write_json_atomic` serializes through the same implementation.

`AtomicFilePolicy` controls modes, parent syncing, syncing newly created directory
ancestors, and refusing symlinked destinations. PRIVATE uses 0700 directories and
0600 files. DURABLE leaves permissions at their default/umask settings. Use these
policies only below application-owned directories: private writes may chmod the
immediate parent. These helpers are not a sandbox against hostile ancestor-path
replacement; callers such as NM retain repository ownership checks and locking.

A parent-sync error can happen **after** rename. A caller requiring rollback must
keep the previous contents. Clipboard retains its best-effort coordinated settings
rollback; it is not a crash-atomic multi-file transaction. Bar's successful write
remains a durability barrier before hardware changes.

`read_bytes_bounded` opens without following the final symlink or blocking on a
FIFO, requires a regular file and checks the bound during reading as well as at
open. NM retains missing/corrupt/available classification and its size policy.

The Tokio byte read/write wrappers offload I/O. Dropping a write future does not
interrupt an accepted filesystem commit.

## Blocking lanes

`BlockingLane` bounds both queued work and running blocking jobs. `try_submit` and
`call_async` admit synchronously, before spawning blocking tasks. `call` is for
synchronous callers only; never invoke it on a Tokio worker or recursively on its
own saturated lane. `Full`, `Closed` and `Panicked` are infrastructure errors that
daemons map into their existing error envelopes.

Shutdown closes admission and drops queued jobs, then waits up to a supplied
budget for running jobs. Blocking jobs cannot be aborted: `LaneShutdown` reports
remaining work instead of claiming cancellation succeeded. Cancelling a reply
waiter does not free a running job's capacity.

NM keeps lane capacities, fast/read/work classification and NetworkManager error
context local. Its D-Bus ingress now has separate request (64 queued / 8 running)
and control (16 queued / 2 running) lanes. Cancellation does not compete for ordinary
ingress capacity, and direct D-Bus clients cannot bypass that ingress bound.

## Response encoding and executor responsiveness

`ServiceBoundary` admitted `run` requests await domain work on the async runtime,
then serialize the result in a blocking job. Large replies cannot monopolize an
executor thread needed by input, timers, cancellation or subscriptions. Domain
handlers must still isolate their own blocking I/O and CPU-heavy projections;
this does not move the entire handler, event forwarding or direct `encode` calls.

The encoder owns the original admission permit and owner/method quota until it
actually finishes. A deadline or lost read waiter may stop waiting, but cannot
abort synchronous encoding or free that capacity early. Effect execution retains
its existing lifetime. Byte limits and outcome-unknown/no-replay behavior remain
in force, including encoder failure. No unbounded per-reply tasks are admitted:
accepted request capacity also bounds encoders. Small replies incur a worker
handoff; this is executor isolation, not a claim of lower serialization CPU or a
hard latency guarantee under saturation.

The single-thread runtime regression gates a real serializer while checking that
a second admitted request and the cleanup lane remain available, and that both
read/effect deadlines retain quotas until encoding completes.

## Operations and forwarding

`OwnedOperations<T>` supplies owner-scoped admission and single-winner terminal
claims. Synchronize admission, insertion and state transitions in the caller's
mutex/actor. `drain()` claims all active records without cloning their IDs or
owners; the caller still chooses cancellation side effects and retained results.
`RecentResults<T>` supplies bounded optional-TTL retention and owned lookup. It does not abort tasks, choose result visibility, interpret progress,
retry work or cross an operation's commit boundary.

App and Bluetooth use shared active-operation records. App, Bluetooth and NM use
shared terminal retention, with their original retention/visibility policies.
Bluetooth gates progress and terminal publication on an active record. Clipboard's
editing/committing cancellation state machine and NM's cooperative cancellation
remain local; neither is replaced by unconditional task abortion.

`forward_watch` releases each watch borrow before awaiting I/O and distinguishes
initial/change delivery. `forward_broadcast` exposes lag explicitly and stops on
source closure. Daemons map those notifications to their existing event names and
recovery actions. `emit_json_event` preserves the supplied emitter's destination,
interface and the domain's envelope fields. It returns emission failures rather
than choosing a global recovery policy.

## Client correlation

`CorrelationPolicy::operation_id` borrows the domain-selected response ID. The
default `response_id` gives it precedence over the standard subscription ID and
allocates only the selected ID. Acceptance checks, event paths and terminal names
remain daemon policy. Existing custom `response_id` implementations still work;
`BasicCorrelation` uses the subscription-only defaults.

JSONL shutdown first drains accepted requests (optionally bounded by
`shutdown_timeout`). Best-effort tracked-ID cancellation then has a separate,
shared five-second budget covering connection acquisition, the ID query and all
cancellation replies. Expiry logs a warning rather than hanging cleanup or
replaying requests; server-owned resources remain subject to owner-loss cleanup.

## Validation and deployment

Framework tests include independent private buses with identical unique names,
owner disappearance and bus failure, private signal delivery, managed lifecycle
and admission, cancellation/completion races, file failure cleanup, bounded reads,
blocking-lane overload/shutdown, resume deduplication and forwarding lag/closure.
Transport tests require `dbus-daemon` (included in the development/check environment).

All five consumers, including app-daemon, use this current sibling checkout.
Never vendor or revision-pin the framework. Cargo consumes live sibling sources;
Nix builds use a single fresh snapshot of tracked worktrees, including dirty files:

```sh
tools/local-build check ../shelllist --keep-going
# On the desktop, check and deploy that same current-source policy:
rebuild
```

No local deployment lock update or framework commit is required. Checks and
deployment within one rebuild use the same captured sources; subsequent edits
are picked up by the next invocation. Third-party dependency locks are separate.
