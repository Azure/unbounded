//! Pinned local services with explicit startup, drain, and one ownership fence.
//!
//! Every lane and helper shard runs the same sequence: start, serve, stop
//! admission, drain, close, fence. Drain finishes all teardown work, including
//! the final checkpoint and control shutdown, so nothing can submit new
//! external I/O after the fence. Fail closed: an unsuccessful fence aborts the
//! process, and a fence still pending at its teardown deadline exits it
//! without running destructors. Neither an error nor thread exit proves that
//! external I/O stopped referencing storage, so a service is dropped only after
//! its fence, and an unwind that would drop it earlier aborts.
use crate::error::{Error, Operation, Result};
use crate::runtime::RequestScope;
use racer_io::Scope as _;
use racer_io::exec::Next;
use racer_io::pin as affinity;
use std::{
    cell::{Cell, RefCell},
    future::Future,
    pin::Pin,
    rc::Rc,
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, Waker},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// Short recheck interval offered to tests and services that poll a condition
/// without a wake source. The group itself never polls on it: stops, closes,
/// and fences wake every waiter through its condvar or waker.
pub const IDLE_WAIT: Duration = Duration::from_millis(1);

/// Unbounded park. Lanes and helpers park until a wake source fires
/// (completion, cross-thread wake, stop, close, or fence) or a deadline
/// reported by a service or scope.
const FOREVER: Duration = Duration::MAX;

/// Park the calling thread until unparked or `timeout` elapses.
fn park_thread(timeout: Duration) {
    if timeout == FOREVER {
        thread::park();
    } else if !timeout.is_zero() {
        thread::park_timeout(timeout);
    }
}

/// Work steps one service turn may run before the lane parks or yields.
pub const WORK_BUDGET: usize = 64;

/// One locally driven service and the CPU on which it is constructed.
#[derive(Clone)]
pub struct Lane {
    /// OS thread name, without embedded NUL bytes.
    pub name: String,

    /// Allowed logical CPU ID.
    pub cpu: usize,
}

/// A pinned thread that cooperatively drives helper services for several lanes.
#[derive(Clone)]
pub struct Helper {
    /// OS thread name, without embedded NUL bytes.
    pub name: String,

    /// Allowed logical CPU ID.
    pub cpu: usize,

    /// Lane indices in `Plan::lanes`. Each lane has at most one helper service.
    pub lanes: Vec<usize>,
}

/// Caller-selected placement and whole-process thread limit.
#[derive(Clone)]
pub struct Plan {
    /// Services to run, with lane zero on the caller of `run`.
    pub lanes: Vec<Lane>,

    /// Optional helper threads and their lane assignments.
    pub helpers: Vec<Helper>,

    /// Whole-process execution budget. `run` uses its caller as lane zero;
    /// `spawn` also counts the thread that spawned the group.
    pub max_threads: usize,
}

/// Builds run on the pinned owner. Local services and futures need not be Send.
/// A helper builds one service per associated lane and drives them cooperatively.
pub trait Factory: Sync {
    /// Construct a lane service on its pinned owner thread.
    fn build_lane(&self, lane: usize) -> Result<Box<dyn Service>>;

    /// Construct a helper shard on the lane's assigned helper thread.
    fn build_helper(&self, _lane: usize) -> Result<Box<dyn Service>> {
        Err(Error::InvalidConfiguration)
    }

    /// Close preallocated endpoints for a lane that never reaches construction.
    /// No accepted work can exist for that lane yet.
    fn abandon_lane(&self, _lane: usize) -> Result<()> {
        Ok(())
    }

    /// Called when teardown begins, not at startup. Override to supply a fresh
    /// lifecycle deadline; this scope never authorizes skipping the fence.
    fn teardown_scope(&self, startup: &RequestScope) -> RequestScope {
        startup.clone()
    }
}

/// Lifecycle futures drive their own local resources. `fence` must not finish
/// until accepted work no longer references resources, even after cancellation.
pub trait Service {
    /// Retain this capability when a lifecycle future drives resources that can
    /// fail while it remains Pending. Reporting wakes group waiters and stops
    /// sibling admission without canceling drain or the ownership fence.
    fn set_failure_reporter(&mut self, _reporter: FailureReporter) {}

    /// Return the wake handle used to drive this service's lifecycle.
    fn waker(&self) -> Result<Waker> {
        Ok(racer_io::exec::thread_waker())
    }

    /// Arrange notification when locally owned work can make progress.
    fn register_driver(&self, _waker: &Waker) {}

    /// Initialize the service before it is announced ready.
    fn start<'a>(&'a mut self, scope: &'a RequestScope) -> Operation<'a, ()>;

    /// Perform at most the caller's budget of steady-state work.
    fn poll_budgeted(&mut self, cx: &mut Context<'_>, budget: usize) -> Result<()>;

    /// Bound the next steady-state wait after polling. Due work returns zero.
    /// Work without a wake source must report its next poll time here.
    fn wait_timeout(&self, maximum: Duration) -> Duration {
        maximum
    }

    /// The lifecycle parker. Lifecycle futures (start, drain, fence) borrow
    /// the service, so their driver parks through this independent handle
    /// until a wake source fires or the parker's next deadline.
    fn parker(&self) -> Box<dyn Park> {
        Box::new(ThreadPark)
    }

    /// Reject new work before draining accepted work.
    fn stop_admission(&mut self) -> Result<()> {
        Ok(())
    }

    /// Drain accepted work and finish every teardown step that can start new
    /// external work, without using cancellation as an ownership fence.
    fn drain<'a>(&'a mut self, scope: &'a RequestScope) -> Operation<'a, ()>;

    /// Close helper submissions after drain has stopped every producer.
    fn close(&mut self) -> Result<()> {
        Ok(())
    }

    /// Prove that external work no longer references service-owned resources.
    /// Failure aborts the process instead of destroying live owners.
    fn fence<'a>(&'a mut self, _scope: &'a RequestScope) -> Operation<'a, ()> {
        Box::pin(async { Ok(()) })
    }
}

/// Parks a lifecycle driver between polls of a service's lifecycle future.
pub trait Park {
    /// Bound the next wait by deadlines without another wake source.
    fn wait_timeout(&self, maximum: Duration) -> Duration {
        maximum
    }

    /// Wait at most `timeout`, returning early when the driver's waker fires.
    /// Always called after a pending poll, even with a zero timeout.
    fn park(&mut self, timeout: Duration) -> Result<()>;
}

/// The default parker: the driver's waker unparks this thread.
struct ThreadPark;

impl Park for ThreadPark {
    fn park(&mut self, timeout: Duration) -> Result<()> {
        park_thread(timeout);
        Ok(())
    }
}

/// Failure and stop capability: cannot authorize resource release.
#[derive(Clone)]
pub struct FailureReporter {
    control: Arc<Control>,
}

impl FailureReporter {
    /// Record the first failure and request that every lane stop admission.
    pub fn report(&self, error: Error) {
        self.control.fail(error);
    }

    /// Request a clean stop ([`StopReason::Requested`]). A service then
    /// returning `Error::Canceled` stops the group without failing it.
    pub fn request_stop(&self) {
        self.control.request_stop(StopReason::Requested);
    }
}

/// Read-only lifecycle diagnostics, not synchronization authority. Counts
/// describe OS execution threads, not helper service shards.
#[derive(Clone, Copy, Default)]
pub struct Stats {
    /// Number of planned lane and helper threads.
    pub total: usize,

    /// Threads whose services finished startup.
    pub ready: usize,

    /// Threads whose services finished their ownership fence, including
    /// unstarted lanes whose preallocated endpoints were closed.
    pub drained: usize,

    /// Threads that exited, including unstarted threads.
    pub done: usize,
}

/// One execution of a placement plan. `run` returns only after every thread
/// fenced its services and exited; nothing is detached.
pub struct Group {
    plan: Plan,

    control: Arc<Control>,

    ran: bool,
}

impl Group {
    /// Store a placement plan without spawning threads or constructing services.
    pub fn new(plan: Plan) -> Self {
        let control = Arc::new(Control::new(&plan));
        Self {
            plan,
            control,
            ran: false,
        }
    }

    /// Snapshot lifecycle progress.
    pub fn stats(&self) -> Stats {
        self.control.lock().stats
    }

    /// Nonmutating preflight for callers allocating resources before `run`.
    /// Startup repeats validation because CPU affinity may have changed.
    pub fn validate(&self) -> Result<()> {
        self.check(0)
    }

    /// Validate placement with `extra` threads outside the plan.
    fn check(&self, extra: usize) -> Result<()> {
        let invalid = || Error::InvalidConfiguration;
        let count = self
            .plan
            .lanes
            .len()
            .checked_add(self.plan.helpers.len())
            .and_then(|n| n.checked_add(extra))
            .ok_or_else(invalid)?;
        if self.ran || self.plan.lanes.is_empty() || count > self.plan.max_threads {
            return Err(invalid());
        }
        let allowed = affinity::current_cpus().map_err(Error::from)?;
        let mut assigned = vec![false; self.plan.lanes.len()];
        for lane in &self.plan.lanes {
            if !allowed.contains(&lane.cpu) || lane.name.contains('\0') {
                return Err(invalid());
            }
        }
        for helper in &self.plan.helpers {
            if helper.lanes.is_empty()
                || !allowed.contains(&helper.cpu)
                || helper.name.contains('\0')
            {
                return Err(invalid());
            }
            for &lane in &helper.lanes {
                if lane >= assigned.len() || assigned[lane] {
                    return Err(invalid());
                }
                assigned[lane] = true;
            }
        }
        Ok(())
    }

    /// Observe the process stop signal ([`racer_io::signal::stop_raised`]) on
    /// every lane turn, stopping with [`StopReason::Signal`].
    pub fn observe_stop_signal(&mut self) {
        self.control.observe_signal.store(true, Ordering::Relaxed);
    }

    /// Why the group stopped, if it stopped without (or before) failing.
    pub fn stop_reason(&self) -> Option<StopReason> {
        self.control.stop_reason()
    }

    /// The first failure recorded so far, if any.
    pub fn failure(&self) -> Option<Error> {
        self.control.result().err()
    }

    /// Run every lane and helper until stopped, with lane zero on the caller,
    /// and return after every service fenced and every thread exited. The
    /// startup scope bounds startup only.
    pub fn run(&mut self, factory: &dyn Factory, scope: &RequestScope) -> Result<()> {
        self.run_checked(factory, scope, false)
    }

    /// Like `run`, but also treat scope expiry as a steady-state stop request.
    /// Teardown and the fence remain uninterruptible.
    #[cfg(test)]
    pub(crate) fn run_with_scope(
        &mut self,
        factory: &dyn Factory,
        scope: &RequestScope,
    ) -> Result<()> {
        self.run_checked(factory, scope, true)
    }

    fn run_checked(
        &mut self,
        factory: &dyn Factory,
        scope: &RequestScope,
        check_scope: bool,
    ) -> Result<()> {
        self.check(0)?;
        self.ran = true;
        self.control
            .check_scope
            .store(check_scope, Ordering::Relaxed);
        record(
            &self.control,
            run_prepared(&self.plan, factory, scope, &self.control),
        );
        self.control.result()
    }

    /// Run the group on a new thread and wait until every service started.
    /// The spawning thread counts against the plan's thread budget. Stop it
    /// with [`Running::stop`] or by dropping the handle.
    pub fn spawn(
        &mut self,
        factory: Arc<dyn Factory + Send>,
        scope: &RequestScope,
    ) -> Result<Running> {
        self.check(1)?;
        self.ran = true;
        let control = self.control.clone();
        let thread_control = control.clone();
        let plan = self.plan.clone();
        let startup = scope.clone();
        let thread_factory = factory.clone();
        let spawned = thread::Builder::new()
            .name(plan.lanes[0].name.clone())
            .spawn(move || {
                record(
                    &thread_control,
                    run_prepared(&plan, &*thread_factory, &startup, &thread_control),
                );
            });
        let thread = match spawned {
            Ok(thread) => thread,
            Err(_) => {
                control.fail(Error::Io);
                for lane in 0..self.plan.lanes.len() {
                    abandon_lane(&*factory, lane, &control);
                }
                return Err(Error::Io);
            }
        };
        let mut running = Running {
            control: control.clone(),
            thread: Some(thread),
        };
        if let Err(error) = control.wait_for(scope, |s| s.stats.ready == s.stats.total) {
            control.fail(error);
            return Err(running.stop().err().unwrap_or(error));
        }
        Ok(running)
    }
}

/// A group running on its own thread. Dropping it stops and joins the group.
pub struct Running {
    control: Arc<Control>,

    thread: Option<JoinHandle<()>>,
}

impl Running {
    /// Snapshot lifecycle progress.
    pub fn stats(&self) -> Stats {
        self.control.lock().stats
    }

    /// Why the group stopped, if it stopped without (or before) failing.
    pub fn stop_reason(&self) -> Option<StopReason> {
        self.control.stop_reason()
    }

    /// Request a clean stop and wait until every service fenced and every
    /// thread exited. Returns the first failure, not the stop.
    pub fn stop(&mut self) -> Result<()> {
        self.control.request_stop(StopReason::Requested);
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            self.control.fail(Error::Io);
        }
        self.control.result()
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

/// Why a group stopped without failing. A stop is not an error: a group that
/// only stopped returns `Ok`, and any real failure recorded before or after
/// the stop is still reported.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopReason {
    /// A process stop signal (see [`racer_io::signal::raise_stop`]).
    Signal,
    /// A service, caller, or startup scope requested the stop
    /// (surfaced by the service as `Error::Canceled`).
    Requested,
}

/// Lane handshakes and the first failure, protected by the group mutex.
struct State {
    stopping: bool,

    stats: Stats,

    error: Option<Error>,

    stop: Option<StopReason>,

    /// Whether each lane's helper shard started (true for lanes without one).
    helper_ready: Vec<bool>,

    /// Whether each lane closed its helper submissions.
    closed: Vec<bool>,

    /// Whether each lane finished its fence.
    fenced: Vec<bool>,
}

impl State {
    /// The error that interrupts a wait: the first failure, or `Canceled`
    /// once a stop was requested.
    fn interrupted(&self) -> Option<Error> {
        self.error.or_else(|| self.stop.map(|_| Error::Canceled))
    }
}

/// Shared lifecycle coordination, independent of service-owned resources.
struct Control {
    state: Mutex<State>,

    changed: Condvar,

    /// Mirrors `State::stopping`, read once per lane turn without the lock.
    stopping: AtomicBool,

    /// Whether lane turns treat startup scope expiry as a stop.
    check_scope: AtomicBool,

    /// Set once any lane closed its helper submissions.
    closing: AtomicBool,

    /// Whether lane turns observe the process stop signal.
    observe_signal: AtomicBool,

    /// Wakes of every parked lane and helper, fired on each state change.
    wakers: Mutex<Vec<Waker>>,
}

impl Control {
    /// Allocate per-lane handshakes and initialize execution counters.
    fn new(plan: &Plan) -> Self {
        let lanes = plan.lanes.len();
        let mut helper_ready = vec![true; lanes];
        for helper in &plan.helpers {
            for &lane in &helper.lanes {
                if let Some(ready) = helper_ready.get_mut(lane) {
                    *ready = false;
                }
            }
        }
        Self {
            state: Mutex::new(State {
                stopping: false,
                stats: Stats {
                    total: lanes + plan.helpers.len(),
                    ..Stats::default()
                },
                error: None,
                stop: None,
                helper_ready,
                closed: vec![false; lanes],
                fenced: vec![false; lanes],
            }),
            changed: Condvar::new(),
            stopping: AtomicBool::new(false),
            check_scope: AtomicBool::new(false),
            closing: AtomicBool::new(false),
            observe_signal: AtomicBool::new(false),
            wakers: Mutex::new(Vec::new()),
        }
    }

    /// Wake `waker` on every later stop, close, or fence.
    fn subscribe(&self, waker: &Waker) {
        self.wakers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(waker.clone());
    }

    /// Notify condition waiters and wake every parked lane and helper.
    fn notify(&self) {
        self.changed.notify_all();
        let wakers = self
            .wakers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for waker in wakers {
            waker.wake();
        }
    }

    /// Recover state after panic so teardown can still make progress.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Return the first recorded error, if any. A stop alone is `Ok`.
    fn result(&self) -> Result<()> {
        self.lock().error.map_or(Ok(()), Err)
    }

    /// The first recorded stop request, if any.
    fn stop_reason(&self) -> Option<StopReason> {
        self.lock().stop
    }

    /// Record a stop request (the first reason is kept) and begin draining.
    fn request_stop(&self, reason: StopReason) {
        let mut state = self.lock();
        let changed = state.stop.is_none() || !state.stopping;
        state.stop.get_or_insert(reason);
        state.stopping = true;
        self.stopping.store(true, Ordering::Release);
        drop(state);
        // Repeated requests change nothing; waking every subscriber again
        // would make all lanes spin while they re-request the same stop.
        if changed {
            self.notify();
        }
    }

    /// Retain the first error and notify all threads to begin draining.
    ///
    /// `Error::Canceled` is the echo of a stop, not a failure, but only when
    /// a real stop exists: one already recorded in the group or the raised
    /// process stop signal (recorded as [`StopReason::Signal`]). A stray
    /// `Canceled` with no stop behind it is a failure, so the process exits
    /// nonzero instead of reporting a clean stop. Drain, checkpoint, or fence
    /// errors during a stop are still reported.
    fn fail(&self, error: Error) {
        let mut state = self.lock();
        if error == Error::Canceled {
            if state.stop.is_some() {
                return;
            }
            if racer_io::signal::stop_raised() {
                drop(state);
                self.request_stop(StopReason::Signal);
                return;
            }
        }
        // An expired scope reports the same error on every poll. Only a
        // real state change may wake subscribers, or every wake would wake
        // every lane again and all cores would spin until teardown ends.
        let changed = state.error.is_none() || !state.stopping;
        state.error.get_or_insert(error);
        state.stopping = true;
        self.stopping.store(true, Ordering::Release);
        drop(state);
        if changed {
            self.notify();
        }
    }

    /// Announce that a lane has closed its helper submissions.
    fn close(&self, lane: usize) {
        self.lock().closed[lane] = true;
        self.closing.store(true, Ordering::Release);
        self.notify();
    }

    /// Announce a completed lane fence to its helper.
    fn fence(&self, lane: usize) {
        let mut state = self.lock();
        state.fenced[lane] = true;
        state.stats.drained += 1;
        drop(state);
        self.notify();
    }

    /// Wait for a condition while checking caller policy outside the lock.
    /// State changes and scope cancellation notify the condvar; only the
    /// scope's own recheck bound limits a wait, never a fixed poll interval.
    fn wait_for(
        self: &Arc<Self>,
        scope: &RequestScope,
        done: impl Fn(&State) -> bool,
    ) -> Result<()> {
        let registration = scope.cancel_wait();
        if let Some(registration) = &registration {
            registration.register(&Waker::from(Arc::new(ConditionWake(self.clone()))));
        }
        let mut state = self.lock();
        loop {
            if let Some(error) = state.interrupted() {
                return Err(error);
            }
            if done(&state) {
                return Ok(());
            }
            // Caller policy may reenter diagnostics. Never call it while
            // holding group state.
            drop(state);
            scope.check()?;
            let recheck = scope.recheck_within();
            state = self.lock();
            if state.interrupted().is_some() || done(&state) {
                continue;
            }
            state = match recheck {
                None => self.changed.wait(state).unwrap_or_else(|e| e.into_inner()),
                Some(recheck) => {
                    self.changed
                        .wait_timeout(state, recheck)
                        .unwrap_or_else(|e| e.into_inner())
                        .0
                }
            };
        }
    }

    /// Apply optional steady-state scope policy and inspect the stop request.
    fn stopping(&self, scope: &RequestScope) -> bool {
        if self.check_scope.load(Ordering::Relaxed) {
            record(self, scope.check());
        }
        self.poll_signal();
        self.stopping.load(Ordering::Acquire)
    }

    /// Turn an observed process stop signal into a [`StopReason::Signal`] stop.
    fn poll_signal(&self) {
        if self.observe_signal.load(Ordering::Relaxed)
            && !self.stopping.load(Ordering::Relaxed)
            && racer_io::signal::stop_raised()
        {
            self.request_stop(StopReason::Signal);
        }
    }

    /// Account a finished thread and, for a lane, close its submissions so
    /// its helper never waits on a lane that is gone.
    fn finish(&self, lane: Option<usize>) {
        if let Some(lane) = lane {
            self.close(lane);
        }
        self.lock().stats.done += 1;
        self.notify();
    }
}

/// Wakes condition waiters when a caller's scope is canceled. Notifying under
/// the state lock orders the wake after any waiter's last check.
struct ConditionWake(Arc<Control>);

impl std::task::Wake for ConditionWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        let _state = self.0.lock();
        self.0.changed.notify_all();
    }
}

/// Thread exit accounting. A panic on a lane or helper thread aborts: the
/// thread may have left services, completions, or handshakes that siblings
/// wait on, and release builds already abort on panic.
struct Finish<'a> {
    control: &'a Control,

    lane: Option<usize>,
}

impl Drop for Finish<'_> {
    fn drop(&mut self) {
        if thread::panicking() {
            std::process::abort();
        }
        self.control.finish(self.lane);
    }
}

/// A service that may be dropped only after its fence. Every lifecycle path
/// fences before the drop; only an unwind can reach it earlier, and that
/// aborts before destructors can free memory the kernel may still own.
struct Owned(Box<dyn Service>);

impl std::ops::Deref for Owned {
    type Target = dyn Service;

    fn deref(&self) -> &Self::Target {
        &*self.0
    }
}

impl std::ops::DerefMut for Owned {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut *self.0
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        if thread::panicking() {
            std::process::abort();
        }
    }
}

/// Record an ordinary lifecycle error without interrupting the fence.
fn record(control: &Control, result: Result<()>) {
    if let Err(error) = result {
        control.fail(error);
    }
}

/// Abort on a failed fence rather than drop externally referenced resources.
fn require_fence(control: &Control, result: Result<()>) {
    if let Err(error) = result {
        control.fail(error);
        // Returning would destroy resources whose ownership is still external.
        std::process::abort();
    }
}

/// Exit status of a process whose ownership fence outlived its teardown deadline.
pub const FENCE_TIMEOUT_EXIT: i32 = 70;

/// Exit without running destructors: a fence that outlives its teardown
/// deadline may still have external I/O referencing live owners, and waiting
/// longer would hang shutdown. Process exit lets the kernel tear down the I/O.
fn fence_timeout() -> ! {
    eprintln!("racer: an ownership fence missed its teardown deadline; exiting");
    std::process::exit(FENCE_TIMEOUT_EXIT);
}

/// Close preallocated endpoints for a lane that never constructed a service.
fn abandon_lane(factory: &dyn Factory, index: usize, control: &Control) {
    require_fence(control, factory.abandon_lane(index));
    control.close(index);
    control.fence(index);
}

/// Spawn scoped peers, drive lane zero, join all peers, and restore caller affinity.
fn run_prepared(
    plan: &Plan,
    factory: &dyn Factory,
    scope: &RequestScope,
    control: &Arc<Control>,
) -> Result<()> {
    let original = match affinity::current_cpus() {
        Ok(original) => original,
        Err(error) => {
            let error = error.into();
            control.fail(error);
            for index in 0..plan.lanes.len() {
                abandon_lane(factory, index, control);
            }
            return Err(error);
        }
    };
    thread::scope(|threads| {
        let mut handles = Vec::new();
        for (index, helper) in plan.helpers.iter().enumerate() {
            let startup = scope.clone();
            let spawned = thread::Builder::new()
                .name(helper.name.clone())
                .spawn_scoped(threads, move || {
                    record(control, helper_thread(factory, helper, startup, control));
                });
            match spawned {
                Ok(handle) => handles.push(handle),
                Err(_) => {
                    control.fail(Error::Io);
                    let missing = plan.helpers.len() - index;
                    let mut state = control.lock();
                    state.stats.done += missing;
                    state.stats.drained += missing;
                    break;
                }
            }
        }
        let mut launched = vec![false; plan.lanes.len()];
        for (index, lane) in plan.lanes.iter().enumerate().skip(1) {
            let startup = scope.clone();
            let spawned =
                thread::Builder::new()
                    .name(lane.name.clone())
                    .spawn_scoped(threads, move || {
                        record(control, lane_thread(factory, lane, index, startup, control));
                    });
            match spawned {
                Ok(handle) => {
                    handles.push(handle);
                    launched[index] = true;
                }
                Err(_) => {
                    control.fail(Error::Io);
                    break;
                }
            }
        }
        for (index, live) in launched.iter().enumerate().skip(1) {
            if !live {
                abandon_lane(factory, index, control);
                control.lock().stats.done += 1;
            }
        }
        record(
            control,
            lane_thread(factory, &plan.lanes[0], 0, scope.clone(), control),
        );
        for handle in handles {
            if handle.join().is_err() {
                control.fail(Error::Io);
            }
        }
    });
    let restore = affinity::set_cpus(&original).map_err(Into::into);
    control.result().and(restore)
}

/// Per-thread wait state shared by a role and its lifecycle future. The
/// future reports the bound on its next wait; the role reports park failures
/// back to the future.
struct Turn {
    /// Longest the next park may last; reset to `FOREVER` after each step.
    wait: Cell<Duration>,

    /// A failed park, consumed by the lifecycle future's next poll.
    parked: Cell<Option<Error>>,
}

impl Turn {
    /// A turn with no bound and no failure.
    fn new() -> Rc<Self> {
        Rc::new(Self {
            wait: Cell::new(FOREVER),
            parked: Cell::new(None),
        })
    }

    /// Lower the next park bound to `wait`.
    fn bound(&self, wait: Duration) {
        self.wait.set(self.wait.get().min(wait));
    }

    /// Take a park failure recorded since the last poll.
    fn take_parked(&self) -> Option<Error> {
        self.parked.take()
    }
}

/// A lane or helper thread as a [`racer_io::exec::Role`]: each step polls the
/// thread's whole lifecycle future once; parking waits on the service's wake
/// sources until the bound the future reported (no fixed recheck interval).
struct LifecycleRole<'a> {
    lifecycle: Pin<Box<dyn Future<Output = ()> + 'a>>,

    waker: Waker,

    park: Box<dyn Park>,

    turn: Rc<Turn>,
}

impl racer_io::exec::Role for LifecycleRole<'_> {
    fn step(&mut self) -> racer_io::Result<Next> {
        let mut cx = Context::from_waker(&self.waker);
        if self.lifecycle.as_mut().poll(&mut cx).is_ready() {
            return Ok(Next::Done);
        }
        let wait = self
            .park
            .wait_timeout(self.turn.wait.replace(FOREVER).min(FOREVER));
        // A zero bound still parks: the park submits work queued by the turn.
        Ok(if wait == FOREVER {
            Next::Idle
        } else {
            Instant::now()
                .checked_add(wait)
                .map_or(Next::Idle, Next::WaitUntil)
        })
    }

    fn park(&mut self, next: Next) -> racer_io::Result<()> {
        let timeout = match next {
            Next::Ready | Next::Done => Duration::ZERO,
            Next::WaitUntil(until) => until.saturating_duration_since(Instant::now()),
            Next::Idle => FOREVER,
        };
        if let Err(error) = self.park.park(timeout) {
            self.turn.parked.set(Some(error));
        }
        Ok(())
    }
}

/// Run `lifecycle` on the calling thread as a role until it finishes.
fn run_role<'a>(
    lifecycle: impl Future<Output = ()> + 'a,
    waker: &Waker,
    park: Box<dyn Park>,
    turn: &Rc<Turn>,
) {
    let mut role = LifecycleRole {
        lifecycle: Box::pin(lifecycle),
        waker: waker.clone(),
        park,
        turn: turn.clone(),
    };
    // Steps and parks report failures through `Turn`, never as errors.
    let _ = racer_io::exec::run(&mut role);
}

/// Drive a lifecycle future; only startup may stop early for caller cancellation.
async fn drive(
    mut operation: Operation<'_, ()>,
    scope: &RequestScope,
    control: &Control,
    startup: bool,
    turn: &Turn,
) -> Result<()> {
    let registration = if startup { scope.cancel_wait() } else { None };
    let mut registered = false;
    std::future::poll_fn(|cx| {
        if let Some(registration) = &registration
            && !registered
        {
            registration.register(cx.waker());
            registered = true;
        }
        if let Some(error) = turn.take_parked() {
            if startup {
                return Poll::Ready(Err(error));
            }
            record(control, Err(error));
        }
        if startup {
            scope.check()?;
            control.poll_signal();
            if control.stopping.load(Ordering::Acquire) {
                return Poll::Ready(Err(Error::Canceled));
            }
        } else {
            // Deadlines diagnose a stuck teardown, never cancel its ownership.
            record(control, scope.check());
        }
        if let Poll::Ready(result) = operation.as_mut().poll(cx) {
            return Poll::Ready(result);
        }
        // Park until a wake source fires: a completion, a cross-thread or
        // group wake, cancellation, the parker's own deadline, or the scope
        // deadline. An expired teardown scope is only diagnosed, so it does
        // not bound the wait.
        if let Some(recheck) = scope.recheck_within()
            && !recheck.is_zero()
        {
            turn.bound(recheck);
        }
        Poll::Pending
    })
    .await
}

/// Poll one bounded service turn and compute its post-poll park limit:
/// the service's next deadline and, when the run scope is checked, the
/// scope's own recheck bound.
fn poll_turn(
    service: &mut dyn Service,
    cx: &mut Context<'_>,
    scope: &RequestScope,
    check_scope: bool,
) -> Result<Duration> {
    service.register_driver(cx.waker());
    service.poll_budgeted(cx, WORK_BUDGET)?;
    let mut wait = service.wait_timeout(FOREVER);
    if check_scope && let Some(recheck) = scope.recheck_within() {
        wait = wait.min(recheck);
    }
    Ok(wait)
}

/// Run a pinned lane through startup, steady-state work, drain, and its fence.
fn lane_thread(
    factory: &dyn Factory,
    lane: &Lane,
    index: usize,
    startup: RequestScope,
    control: &Arc<Control>,
) -> Result<()> {
    let _finish = Finish {
        control,
        lane: Some(index),
    };
    if let Err(error) = affinity::pin_cpu(lane.cpu)
        .map_err(Into::into)
        .and_then(|()| control.wait_for(&startup, |s| s.helper_ready[index]))
    {
        abandon_lane(factory, index, control);
        return Err(error);
    }
    let mut service = match factory.build_lane(index) {
        Ok(service) => Owned(service),
        Err(error) => {
            abandon_lane(factory, index, control);
            return Err(error);
        }
    };
    service.set_failure_reporter(FailureReporter {
        control: control.clone(),
    });
    let waker = service.waker().unwrap_or_else(|error| {
        control.fail(error);
        racer_io::exec::thread_waker()
    });
    control.subscribe(&waker);
    let park = service.parker();
    let turn = Turn::new();
    let lifecycle = lane_lifecycle(service, factory, index, startup, control, turn.clone());
    run_role(lifecycle, &waker, park, &turn);
    Ok(())
}

/// The lane lifecycle: start, serve, stop admission, drain, close, fence.
async fn lane_lifecycle(
    mut service: Owned,
    factory: &dyn Factory,
    index: usize,
    startup: RequestScope,
    control: &Arc<Control>,
    turn: Rc<Turn>,
) {
    let started = drive(service.start(&startup), &startup, control, true, &turn).await;
    if started.is_ok() {
        control.lock().stats.ready += 1;
        control.changed.notify_all();
        let check_scope = control.check_scope.load(Ordering::Relaxed);
        let registration = if check_scope {
            startup.cancel_wait()
        } else {
            None
        };
        let mut registered = false;
        std::future::poll_fn(|cx| {
            if let Some(registration) = &registration
                && !registered
            {
                registration.register(cx.waker());
                registered = true;
            }
            if let Some(error) = turn.take_parked() {
                control.fail(error);
                return Poll::Ready(());
            }
            if control.stopping(&startup) {
                return Poll::Ready(());
            }
            match poll_turn(&mut *service, cx, &startup, check_scope) {
                // Parks until a wake source fires or the service's own deadline.
                Ok(wait) => {
                    turn.bound(wait);
                    Poll::Pending
                }
                Err(error) => {
                    control.fail(error);
                    Poll::Ready(())
                }
            }
        })
        .await;
    } else {
        record(control, started);
    }
    record(control, service.stop_admission());
    let teardown = &factory.teardown_scope(&startup);
    record(
        control,
        drive(service.drain(teardown), teardown, control, false, &turn).await,
    );
    record(control, service.close());
    control.close(index);
    let fenced = drive(
        fence_operation(service.fence(teardown), teardown, control),
        teardown,
        control,
        false,
        &turn,
    )
    .await;
    require_fence(control, fenced);
    control.fence(index);
    // The service drops here, after its fence.
}

/// Construct and drive helper shards cooperatively on their shared pinned thread.
fn helper_thread(
    factory: &dyn Factory,
    helper: &Helper,
    startup: RequestScope,
    control: &Arc<Control>,
) -> Result<()> {
    let _finish = Finish {
        control,
        lane: None,
    };
    if let Err(error) = affinity::pin_cpu(helper.cpu) {
        control.lock().stats.drained += 1;
        return Err(error.into());
    }
    let waker = racer_io::exec::thread_waker();
    let mut services = Vec::new();
    for &index in &helper.lanes {
        match factory.build_helper(index) {
            Ok(service) => {
                let mut service = Owned(service);
                service.set_failure_reporter(FailureReporter {
                    control: control.clone(),
                });
                services.push((index, service));
            }
            Err(error) => {
                control.fail(error);
                break;
            }
        }
    }
    let registration = startup.cancel_wait();
    if let Some(registration) = &registration {
        registration.register(&waker);
    }
    control.subscribe(&waker);
    let turn = Turn::new();
    let lifecycle = helper_lifecycle(services, factory, &startup, control, &waker, &turn);
    run_role(lifecycle, &waker, Box::new(ThreadPark), &turn);
    Ok(())
}

/// The helper thread lifecycle: drive every shard through its fence, then
/// drop the shards together.
async fn helper_lifecycle(
    mut services: Vec<(usize, Owned)>,
    factory: &dyn Factory,
    startup: &RequestScope,
    control: &Control,
    waker: &Waker,
    turn: &Turn,
) {
    let indices: Vec<_> = services.iter().map(|(i, _)| *i).collect();
    let mut ready = false;
    let operations = services
        .iter_mut()
        .map(|(index, service)| {
            helper_service(
                *index, service, factory, startup, control, waker, &turn.wait,
            )
        })
        .collect();
    poll_helpers(operations, control, || {
        if ready {
            return;
        }
        let mut state = control.lock();
        if !indices.is_empty() && indices.iter().all(|i| state.helper_ready[*i]) {
            state.stats.ready += 1;
            ready = true;
            control.changed.notify_all();
        }
    })
    .await;
    control.lock().stats.drained += 1;
    control.changed.notify_all();
    // Every shard fenced; they drop here together.
}

/// Drive one helper shard: start, serve until its lane closes, drain, keep
/// serving its lane's completions until the lane fenced, then fence.
fn helper_service<'a>(
    index: usize,
    service: &'a mut Owned,
    factory: &'a dyn Factory,
    startup: &'a RequestScope,
    control: &'a Control,
    waker: &'a Waker,
    park: &'a Cell<Duration>,
) -> Operation<'a, ()> {
    // Outside the steady state, lifecycle futures wake through `waker`; the
    // startup scope's recheck, then the teardown scope's, bounds the helper's
    // park, so a stuck fence still reaches its deadline.
    let steady = Rc::new(Cell::new(false));
    let phase = steady.clone();
    let teardown_bound = Rc::new(RefCell::new(None::<RequestScope>));
    let teardown_slot = teardown_bound.clone();
    let mut operation: Operation<'a, ()> = Box::pin(async move {
        let started = Box::pin(async {
            service.register_driver(waker);
            let mut operation = service.start(startup);
            std::future::poll_fn(|cx| {
                startup.check()?;
                if control.stopping.load(Ordering::Acquire) {
                    return Poll::Ready(Err(Error::Canceled));
                }
                operation.as_mut().poll(cx)
            })
            .await
        })
        .await;
        if started.is_ok() {
            control.lock().helper_ready[index] = true;
            control.changed.notify_all();
        } else {
            record(control, started);
        }
        phase.set(true);
        std::future::poll_fn(|cx| {
            record(control, {
                service.register_driver(waker);
                service.poll_budgeted(cx, 1)
            });
            park.set(park.get().min(service.wait_timeout(FOREVER)));
            // Skip the group lock until some lane has closed.
            if control.closing.load(Ordering::Acquire) && control.lock().closed[index] {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
        phase.set(false);
        let teardown = &factory.teardown_scope(startup);
        *teardown_slot.borrow_mut() = Some(teardown.clone());
        record(control, service.stop_admission());
        record(
            control,
            diagnose_operation(
                Box::pin(async {
                    service.register_driver(waker);
                    service.drain(teardown).await
                }),
                teardown,
                control,
            )
            .await,
        );
        record(control, service.close());
        std::future::poll_fn(|cx| {
            record(control, teardown.check());
            record(control, {
                service.register_driver(waker);
                service.poll_budgeted(cx, 1)
            });
            if control.lock().fenced[index] {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
        // Helpers can own independent resources, not just lane completions.
        // Fence those, polling sibling futures fairly.
        service.register_driver(waker);
        fence_operation(service.fence(teardown), teardown, control).await
    });
    Box::pin(std::future::poll_fn(move |cx| {
        let result = operation.as_mut().poll(cx);
        if !steady.get() {
            match &*teardown_bound.borrow() {
                // An expired teardown scope is only diagnosed until the fence
                // check exits, so a zero recheck does not bound the park.
                Some(teardown) => {
                    if let Some(recheck) = teardown.recheck_within()
                        && !recheck.is_zero()
                    {
                        park.set(park.get().min(recheck));
                    }
                }
                None => {
                    if let Some(recheck) = startup.recheck_within() {
                        park.set(park.get().min(recheck));
                    }
                }
            }
        }
        result
    }))
}

/// Abort if a fence fails, and exit if it is still pending at its deadline.
fn fence_operation<'a>(
    mut operation: Operation<'a, ()>,
    scope: &'a RequestScope,
    control: &'a Control,
) -> Operation<'a, ()> {
    Box::pin(std::future::poll_fn(move |cx| {
        match operation.as_mut().poll(cx) {
            Poll::Pending => {
                if scope.check() == Err(Error::DeadlineExceeded) {
                    fence_timeout();
                }
                Poll::Pending
            }
            Poll::Ready(result) => {
                require_fence(control, result);
                Poll::Ready(Ok(()))
            }
        }
    }))
}

/// Report expired teardown policy without canceling the underlying future.
fn diagnose_operation<'a>(
    mut operation: Operation<'a, ()>,
    scope: &'a RequestScope,
    control: &'a Control,
) -> Operation<'a, ()> {
    Box::pin(std::future::poll_fn(move |cx| {
        record(control, scope.check());
        operation.as_mut().poll(cx)
    }))
}

/// Rotate helper polling fairly and retain every future through its fence.
/// Each poll is one pass over every live future; between passes the helper
/// parks until a wake (a wake during the pass makes the park return at once)
/// or the bound the futures reported.
async fn poll_helpers(
    operations: Vec<Operation<'_, ()>>,
    control: &Control,
    mut after_pass: impl FnMut(),
) {
    let mut operations: Vec<_> = operations.into_iter().map(Some).collect();
    let mut remaining = operations.len();
    let mut first = 0;
    std::future::poll_fn(|cx| {
        for offset in 0..operations.len() {
            let index = (first + offset) % operations.len();
            if let Some(operation) = &mut operations[index]
                && let Poll::Ready(result) = operation.as_mut().poll(cx)
            {
                require_fence(control, result);
                operations[index] = None;
                remaining -= 1;
            }
        }
        after_pass();
        if !operations.is_empty() {
            first = (first + 1) % operations.len();
        }
        if remaining == 0 {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
}

/// Drive resource completions while a local operation borrows its service graph.
///
/// Each poll first drives the resources (`poll`, which also registers the
/// task's waker with them), then the operation. Nothing here waits or wakes
/// itself: the surrounding lifecycle driver parks on the resources' wake
/// sources (completions, cross-thread wakes, alarms, and scope deadlines).
///
/// Backend failures are reported immediately but do not abandon the operation.
/// Its completion fence runs to completion, then the first backend error wins.
pub fn drive_local_with<'a, T: 'a>(
    mut operation: Operation<'a, T>,
    reporter: Option<&'a FailureReporter>,
    mut poll: impl FnMut(&Waker) -> Result<()> + 'a,
) -> Operation<'a, T> {
    let mut error = None;
    Box::pin(std::future::poll_fn(move |cx| {
        if let Err(failure) = poll(cx.waker()) {
            if let Some(reporter) = reporter {
                reporter.report(failure);
            }
            error.get_or_insert(failure);
        }
        match operation.as_mut().poll(cx) {
            Poll::Ready(result) => Poll::Ready(error.map_or(result, Err)),
            Poll::Pending => Poll::Pending,
        }
    }))
}

/// Lifecycle ordering, failure injection, affinity, and cooperative fencing regressions.
#[cfg(test)]
mod tests;
