# Racer reactor wake handshake

PR1a keeps a worker's ordinary running wakes in memory and uses its eventfd
only to interrupt a possible kernel sleep. The implementation is in
`cmd/racer/io/src/ring/mod.rs` (`WakeHandle`, `ParkGuard`, `Reactor::reap`, and
`Reactor::park`); deterministic interleavings are in `ring/wake_tests.rs`.

Code references for the contract below:

- State transitions and cleanup: `cmd/racer/io/src/ring/mod.rs:251`,
  `cmd/racer/io/src/ring/mod.rs:285`, `cmd/racer/io/src/ring/mod.rs:291`,
  and `cmd/racer/io/src/ring/mod.rs:323`.
- Turn acknowledgment, wake CQEs, and parking:
  `cmd/racer/io/src/ring/mod.rs:1046`, `cmd/racer/io/src/ring/mod.rs:1088`,
  and `cmd/racer/io/src/ring/mod.rs:1303`.
- Owner ordering: `cmd/racer/io/src/exec.rs:284`,
  `cmd/racer/io/src/exec.rs:418`, `cmd/racer/authority/src/rt.rs:155`,
  `cmd/racer/src/worker.rs:607`, `cmd/racer/src/worker.rs:881`,
  `cmd/racer/src/worker.rs:921`, and
  `cmd/racer/src/lifecycle/mod.rs:1644`.

## State and ordering

One atomic state is shared by the owner and every wake producer:

| State | Meaning |
| --- | --- |
| Running | The owner is active and has no unacknowledged notification. |
| Notified | The owner must process another turn before it may sleep. |
| Parked | The owner has committed to a possible wait. |

`wake` exchanges the state to Notified with acquire/release ordering. It
writes the eventfd only when the previous state was Parked. Even a coalesced
wake performs the publishing RMW. The owner acknowledges notifications with
an acquire/release exchange to Running at the start of `reap`, before
processing completions, task queues, and other owner work. A wake produced
during that work stays Notified until the next turn.

`park` changes Running to Parked with an acquire/release compare-exchange.
If the state is already Notified, it submits queued I/O without waiting.
There is no check-then-sleep gap: an earlier producer prevents the transition,
and a later producer observes Parked and signals the eventfd. Zero/expired
timeouts submit without publishing Parked.

A guard changes Parked back to Running on every wait exit, including timeout,
transient error, fatal error, simulated clock error, and unwinding. It uses
compare-exchange, not a store, so a racing Notified state survives. A producer
can be delayed between its exchange and its eventfd write. Such an old signal
may arrive in a later turn or wait and cause a harmless extra completion.
Draining a wake CQE therefore never acknowledges memory notifications.

## Owner integration

- Start a turn with `reap`, then process ready tasks and application work,
  then decide whether to park. `has_ready` observes but does not consume a
  notification. A notification alone is sufficient to request another turn.
- `LocalExecutor::block_on`, `exec::Lane`, and the authority executor already
  use this order. The scoped adapter's `poll_budgeted` starts the same turn;
  its `wait` and both shutdown loops delegate to `Reactor::park`.
- Production `drivers::ThreadWake` continues forwarding same-thread and
  remote wakes through `ReactorWake`. It needs no thread-ID special case:
  wakes while running are memory-only at the shared endpoint.
  `worker::poll_runtime` reaps before draining crypto; `IoService` and
  `lifecycle::drive_local_with` drive those resources before service futures.
  Joined application/runtime fences share one outer resource driver. Neither
  sibling fencing nor a runtime fence phase transition may reap again after
  a pending application fence has produced a wake in that parent poll.
  Self-waking fence and independent ownership regressions are in
  `cmd/racer/src/worker/fence_tests.rs`.
- Lifecycle stop and scope predicates checked before a service/resource poll
  are checked again if the poll would leave the lifecycle pending, before
  the driver can park. A wake published between the first check and `reap`
  is acknowledged by that reap. The post-poll check observes its stop or
  cancellation state instead of relying on another wake. Later notifications
  still prevent or interrupt parking.
  Steady-state lanes and startup's `drive` follow this rule in
  `cmd/racer/src/lifecycle/mod.rs:1334` and `:1201`. Lane teardown diagnoses
  scope failure on that same pass without canceling its pending operation. Helper close
  and fence predicates already follow resource polling, and helper startup
  uses a thread-unpark token that reactor acknowledgment cannot consume.
  Deterministic check-to-reap interleavings and drain/join coverage are in
  `cmd/racer/src/lifecycle/tests/stop.rs`.
- The simulated backend uses the same states, skips virtual-time advancement
  when notified, and never leaves the endpoint Parked after returning.
- Stopping admission is not a completion fence and does not disable the wake
  poll. A stopped reactor still re-arms a finished poll while draining. A
  deferred poll re-arm failure is retried before parking; failure to arm
  returns an error rather than sleeping without a wake source.

## Integration with io_uring submission changes

This change intentionally leaves `ring/uring.rs` untouched. The handshake
wraps its existing `UringDriver::wait` API. Any submission-batching or deferred
task-work change must preserve these requirements:

1. The wake poll is queued before a possible blocking wait.
2. The Parked guard spans every blocking wait path, including fallback waits.
3. A notified/zero-timeout park still flushes queued submissions.
4. A wait that returns early because CQEs are already available, or because
   submission failed transiently, returns through the guard like any other
   wait. It must not acknowledge notifications itself.
5. Wake CQEs only drain the eventfd and track poll re-arming; they do not
   clear the memory notification.
