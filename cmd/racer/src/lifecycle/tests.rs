use super::*;
use crate::model::RequestId;
use std::{
    collections::BTreeSet,
    rc::Rc,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

/// Untimed lifecycle policy for tests that control shutdown explicitly.
fn test_scope() -> RequestScope {
    RequestScope::untimed(RequestId([0; 16]), racer_io::Clock::host()).unwrap()
}

/// Lifecycle policy whose deadline has already passed.
fn expired() -> RequestScope {
    RequestScope::host(RequestId([0; 16]), Instant::now()).unwrap()
}

/// Compute wait policy after polling.
#[test]
fn steady_state_wait_is_post_poll_bounded() {
    /// Service that exposes whether polling preceded its wait-policy callback.
    struct Waiting {
        polled: bool,

        wait: Duration,
    }

    impl Service for Waiting {
        /// Complete startup without external resources.
        fn start<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
            Box::pin(async { Ok(()) })
        }

        /// Verify the lane budget and record a completed service turn.
        fn poll_budgeted(&mut self, _: &mut Context<'_>, budget: usize) -> Result<()> {
            assert_eq!(budget, WORK_BUDGET);
            self.polled = true;
            Ok(())
        }

        /// Assert post-poll ordering.
        fn wait_timeout(&self, maximum: Duration) -> Duration {
            assert!(self.polled, "wait policy must observe the completed poll");
            assert_eq!(maximum, FOREVER);
            self.wait
        }

        /// Complete drain without retaining any resources.
        fn drain<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
            Box::pin(async { Ok(()) })
        }
    }
    let mut cx = Context::from_waker(Waker::noop());
    let distant = RequestScope::host(
        RequestId([0; 16]),
        Instant::now() + Duration::from_secs(3600),
    )
    .unwrap();
    for wait in [Duration::ZERO, IDLE_WAIT / 2, IDLE_WAIT, IDLE_WAIT * 2] {
        for (scope, check, expected) in [
            (test_scope(), false, wait),
            (test_scope(), true, wait),
            (distant.clone(), true, wait),
            (expired(), false, wait),
            (expired(), true, Duration::ZERO),
        ] {
            let mut service = Waiting {
                polled: false,
                wait,
            };
            assert_eq!(
                poll_turn(&mut service, &mut cx, &scope, check),
                Ok(expected)
            );
        }
    }
}

/// Thread-exit accounting closes the lane but never grants fence authority.
#[test]
fn exit_is_not_a_fence() {
    let control = Control::new(&plan(1));
    drop(Finish {
        control: &control,
        lane: Some(0),
    });
    assert!(control.lock().closed[0]);
    assert!(!control.lock().fenced[0]);
    assert_eq!(control.lock().stats.done, 1);
    assert_eq!(control.lock().stats.drained, 0);
}

/// A requested stop is not a failure: it records a stop reason and leaves the
/// result clean, the `Canceled` echo of that stop is absorbed, and real
/// failures before or after it are reported and the first one is kept.
#[test]
fn stop_is_not_an_error_but_later_failures_are_kept() {
    let control = Control::new(&plan(1));
    control.request_stop(StopReason::Requested);
    control.fail(Error::Canceled);
    assert_eq!(control.result(), Ok(()));
    assert_eq!(control.stop_reason(), Some(StopReason::Requested));
    assert_eq!(control.lock().interrupted(), Some(Error::Canceled));
    control.request_stop(StopReason::Signal);
    assert_eq!(control.stop_reason(), Some(StopReason::Requested));
    control.fail(Error::Io);
    assert_eq!(control.result(), Err(Error::Io));
    control.fail(Error::DeadlineExceeded);
    control.fail(Error::Canceled);
    assert_eq!(control.result(), Err(Error::Io));

    let control = Control::new(&plan(1));
    control.fail(Error::DeadlineExceeded);
    control.request_stop(StopReason::Requested);
    control.fail(Error::Canceled);
    assert_eq!(control.result(), Err(Error::DeadlineExceeded));
    assert_eq!(control.stop_reason(), Some(StopReason::Requested));
}

/// A `Canceled` with no stop behind it (none recorded, no stop signal) is a
/// failure, not a clean stop, so the process exits nonzero.
#[test]
fn canceled_without_a_stop_is_a_failure() {
    assert!(!racer_io::signal::stop_raised());
    let control = Control::new(&plan(1));
    control.fail(Error::Canceled);
    assert_eq!(control.result(), Err(Error::Canceled));
    assert_eq!(control.stop_reason(), None);
    assert_eq!(control.lock().interrupted(), Some(Error::Canceled));
}

/// Run this test binary again as a child selecting `test` with `mode` in
/// `variable`, and return its exit status.
fn child(test: &str, variable: &str, mode: &str) -> std::process::ExitStatus {
    std::process::Command::new("timeout")
        .args(["--signal=TERM", "--kill-after=1s", "10s"])
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env(variable, mode)
        .status()
        .unwrap()
}

/// Do not produce core files for a deliberately fatal child.
fn disable_core_dumps() {
    let limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: both calls only change this child process's own limits.
    unsafe {
        libc::setrlimit(libc::RLIMIT_CORE, &limit);
        libc::prctl(libc::PR_SET_DUMPABLE, 0);
    }
}

/// Failed fences and unwinds through a live service abort before the service
/// is destroyed.
#[test]
fn fence_failure_aborts_before_service_drop() {
    use std::os::unix::process::ExitStatusExt;

    const CHILD: &str = "RUNTIME_FENCE_FAILURE_CHILD";
    if let Ok(mode) = std::env::var(CHILD) {
        disable_core_dumps();

        /// Service that injects a chosen failure and detects unsafe release.
        struct Fatal {
            mode: String,

            /// Whether this service is the one the mode targets.
            armed: bool,

            reporter: Option<FailureReporter>,
        }

        impl Drop for Fatal {
            /// Exit distinctly if the targeted service is ever destroyed.
            fn drop(&mut self) {
                if self.armed {
                    std::process::exit(99);
                }
            }
        }

        impl Service for Fatal {
            fn set_failure_reporter(&mut self, reporter: FailureReporter) {
                self.reporter = Some(reporter);
            }

            fn start<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
                Box::pin(async { Ok(()) })
            }

            /// Stop on the first lane turn, or panic there when requested.
            fn poll_budgeted(&mut self, _: &mut Context<'_>, budget: usize) -> Result<()> {
                if budget != WORK_BUDGET {
                    return Ok(());
                }
                assert!(!(self.armed && self.mode.ends_with("panic")), "poll");
                self.reporter.as_ref().unwrap().request_stop();
                Err(Error::Canceled)
            }

            fn drain<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
                Box::pin(async { Ok(()) })
            }

            /// Inject construction or result failure into the targeted fence.
            fn fence<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
                let armed = self.armed;
                assert!(
                    !(armed && self.mode.ends_with("construct")),
                    "fence construction"
                );
                let fail = armed && self.mode.ends_with("error");
                Box::pin(async move { if fail { Err(Error::Io) } else { Ok(()) } })
            }
        }

        /// Build lane and helper services, arming the one `mode` targets.
        struct FatalFactory(String);

        impl Factory for FatalFactory {
            fn build_lane(&self, _: usize) -> Result<Box<dyn Service>> {
                Ok(Box::new(Fatal {
                    mode: self.0.clone(),
                    armed: self.0.starts_with("lane"),
                    reporter: None,
                }))
            }

            fn build_helper(&self, _: usize) -> Result<Box<dyn Service>> {
                Ok(Box::new(Fatal {
                    mode: self.0.clone(),
                    armed: self.0.starts_with("helper"),
                    reporter: None,
                }))
            }
        }
        let mut plan = plan(2);
        if mode.starts_with("helper") {
            plan.helpers.push(Helper {
                name: "fatal-helper".into(),
                cpu: plan.lanes[0].cpu,
                lanes: vec![0],
            });
        }
        let _ = Group::new(plan).run(&FatalFactory(mode), &test_scope());
        std::process::exit(98);
    }
    for mode in [
        "lane-error",
        "lane-construct",
        "lane-panic",
        "helper-error",
        "helper-construct",
    ] {
        let status = child(
            "lifecycle::tests::fence_failure_aborts_before_service_drop",
            CHILD,
            mode,
        );
        assert_eq!(status.signal(), Some(libc::SIGABRT), "{mode}: {status}");
    }
}

/// A lane or helper fence still pending at its teardown deadline exits the
/// process without destroying the service, whether the deadline has already
/// passed when teardown starts or passes while the thread is parked.
#[test]
fn fence_timeout_exits_without_destructors() {
    const CHILD: &str = "RUNTIME_FENCE_TIMEOUT_CHILD";
    if let Some(mode) = std::env::var_os(CHILD) {
        let mode = mode.into_string().unwrap();
        /// A service whose fence never completes when armed.
        struct Stuck {
            armed: bool,
            reporter: Option<FailureReporter>,
        }

        impl Drop for Stuck {
            fn drop(&mut self) {
                if self.armed {
                    std::process::exit(99);
                }
            }
        }

        impl Service for Stuck {
            fn set_failure_reporter(&mut self, reporter: FailureReporter) {
                self.reporter = Some(reporter);
            }

            fn start<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
                Box::pin(async { Ok(()) })
            }

            /// Stop on the first lane turn.
            fn poll_budgeted(&mut self, _: &mut Context<'_>, budget: usize) -> Result<()> {
                if budget != WORK_BUDGET {
                    return Ok(());
                }
                self.reporter.as_ref().unwrap().request_stop();
                Err(Error::Canceled)
            }

            fn drain<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
                Box::pin(async { Ok(()) })
            }

            fn fence<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
                if self.armed {
                    Box::pin(std::future::pending())
                } else {
                    Box::pin(async { Ok(()) })
                }
            }
        }

        /// Arm the lane or helper fence; teardown runs under an expired or
        /// short deadline.
        struct StuckFactory(String);

        impl Factory for StuckFactory {
            fn build_lane(&self, _: usize) -> Result<Box<dyn Service>> {
                Ok(Box::new(Stuck {
                    armed: self.0.starts_with("lane"),
                    reporter: None,
                }))
            }

            fn build_helper(&self, _: usize) -> Result<Box<dyn Service>> {
                Ok(Box::new(Stuck {
                    armed: self.0.starts_with("helper"),
                    reporter: None,
                }))
            }

            fn teardown_scope(&self, _: &RequestScope) -> RequestScope {
                if self.0.ends_with("expired") {
                    expired()
                } else {
                    RequestScope::host(
                        RequestId([0; 16]),
                        Instant::now() + Duration::from_millis(200),
                    )
                    .unwrap()
                }
            }
        }
        let mut plan = plan(2);
        if mode.starts_with("helper") {
            plan.helpers.push(Helper {
                name: "stuck-helper".into(),
                cpu: plan.lanes[0].cpu,
                lanes: vec![0],
            });
        }
        let _ = Group::new(plan).run(&StuckFactory(mode), &test_scope());
        std::process::exit(98);
    }
    for mode in [
        "lane-expired",
        "lane-later",
        "helper-expired",
        "helper-later",
    ] {
        let status = child(
            "lifecycle::tests::fence_timeout_exits_without_destructors",
            CHILD,
            mode,
        );
        assert_eq!(status.code(), Some(FENCE_TIMEOUT_EXIT), "{mode}: {status}");
    }
}

/// Expired teardown policy reports an error without dropping a pending future.
#[test]
fn teardown_deadline_is_diagnostic_not_detachment() {
    let control = Control::new(&plan(1));
    let polls = Cell::new(0);
    let operation = Box::pin(std::future::poll_fn(|_| {
        polls.set(polls.get() + 1);
        if polls.get() == 4 {
            Poll::Ready(Ok(()))
        } else {
            Poll::Pending
        }
    }));
    let scope = expired();
    let mut operation = diagnose_operation(operation, &scope, &control);
    let mut cx = Context::from_waker(Waker::noop());
    while operation.as_mut().poll(&mut cx).is_pending() {}
    assert_eq!(polls.get(), 4);
    assert_eq!(control.result(), Err(Error::DeadlineExceeded));
}

/// Place one lane on an allowed CPU with a caller-selected thread budget.
fn plan(max_threads: usize) -> Plan {
    let cpu = *affinity::current_cpus().unwrap().first().unwrap();
    Plan {
        lanes: vec![Lane {
            name: "generic-lane".into(),
            cpu,
        }],
        helpers: Vec::new(),
        max_threads,
    }
}

/// Construction policy and shared lifecycle instrumentation for a local service.
struct Recipe {
    cpu: usize,

    events: Arc<Mutex<Vec<&'static str>>>,

    stop: Arc<AtomicBool>,

    drain_error: Option<Error>,
}

/// Non-Send service that records lifecycle order and verifies owner-thread destruction.
struct Local {
    events: Arc<Mutex<Vec<&'static str>>>,

    owner: Rc<thread::ThreadId>,

    stop: Arc<AtomicBool>,

    drain_error: Option<Error>,

    reporter: Option<FailureReporter>,
}

impl Factory for Recipe {
    /// Verify affinity before constructing a thread-confined service.
    fn build_lane(&self, _: usize) -> Result<Box<dyn Service>> {
        assert_eq!(
            affinity::current_cpus().unwrap(),
            BTreeSet::from([self.cpu])
        );
        Ok(Box::new(Local {
            events: self.events.clone(),
            owner: Rc::new(thread::current().id()),
            stop: self.stop.clone(),
            drain_error: self.drain_error,
            reporter: None,
        }))
    }
}

impl Drop for Local {
    /// Verify owner-thread destruction and record the final lifecycle event.
    fn drop(&mut self) {
        assert_eq!(*self.owner, thread::current().id());
        self.events.lock().unwrap().push("drop");
    }
}

impl Service for Local {
    /// Keep the capability used to request an explicit stop.
    fn set_failure_reporter(&mut self, reporter: FailureReporter) {
        self.reporter = Some(reporter);
    }

    /// Record startup when its future is driven.
    fn start<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
        Box::pin(async {
            self.events.lock().unwrap().push("start");
            Ok(())
        })
    }

    /// Verify bounded polling and inject an explicit stop request.
    fn poll_budgeted(&mut self, _: &mut Context<'_>, budget: usize) -> Result<()> {
        assert_eq!(budget, 64);
        if self.stop.load(Ordering::SeqCst) {
            self.reporter.as_ref().unwrap().request_stop();
            Err(Error::Canceled)
        } else {
            Ok(())
        }
    }

    /// Record that admission stops before drain begins.
    fn stop_admission(&mut self) -> Result<()> {
        self.events.lock().unwrap().push("stop");
        Ok(())
    }

    /// Record completed draining of accepted work.
    fn drain<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
        Box::pin(async {
            self.events.lock().unwrap().push("drain");
            self.drain_error.map_or(Ok(()), Err)
        })
    }

    /// Record closure of helper submissions after drain.
    fn close(&mut self) -> Result<()> {
        self.events.lock().unwrap().push("close");
        Ok(())
    }

    /// Record the ownership fence.
    fn fence<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
        Box::pin(async {
            self.events.lock().unwrap().push("fence");
            Ok(())
        })
    }
}

/// Create lifecycle instrumentation for the plan's coordinator lane.
fn recipe(plan: &Plan) -> Recipe {
    Recipe {
        cpu: plan.lanes[0].cpu,
        events: Arc::default(),
        stop: Arc::default(),
        drain_error: None,
    }
}

/// A stop requested while running is a clean exit, but a drain failure
/// after that stop is reported instead of being swallowed. Either way the
/// service runs one fence before it is dropped.
#[test]
fn drain_failure_after_stop_is_reported() {
    for (drain_error, expected) in [(None, Ok(())), (Some(Error::Io), Err(Error::Io))] {
        let plan = plan(1);
        let mut factory = recipe(&plan);
        factory.drain_error = drain_error;
        factory.stop.store(true, Ordering::SeqCst);
        let mut group = Group::new(plan);
        assert_eq!(group.run(&factory, &test_scope()), expected);
        assert_eq!(group.stop_reason(), Some(StopReason::Requested));
        assert_eq!(
            *factory.events.lock().unwrap(),
            ["start", "stop", "drain", "close", "fence", "drop"]
        );
        assert_eq!(group.stats().drained, 1);
        assert_eq!(group.stats().done, 1);
        // A group runs once.
        assert_eq!(
            group.run(&factory, &test_scope()),
            Err(Error::InvalidConfiguration)
        );
    }
}

/// Dropping a spawned group stops it, fences its lane once, and destroys the
/// service on its owner thread.
#[test]
fn spawned_drop_stops_after_one_fence() {
    let plan = plan(2);
    let factory = Arc::new(recipe(&plan));
    {
        let running = Group::new(plan)
            .spawn(factory.clone(), &test_scope())
            .unwrap();
        assert_eq!(running.stats().ready, 1);
        assert_eq!(running.stop_reason(), None);
    }
    assert_eq!(
        *factory.events.lock().unwrap(),
        ["start", "stop", "drain", "close", "fence", "drop"]
    );
}

/// Reject invalid placement, duplicate helper ownership, and exhausted thread budgets.
#[test]
fn plans_reject_invalid_links_and_count_external_caller() {
    let plan = plan(1);
    let group = Group::new(plan.clone());
    assert_eq!(group.validate(), Ok(()));
    assert_eq!(
        Group::new(plan.clone())
            .spawn(Arc::new(recipe(&plan)), &test_scope())
            .err(),
        Some(Error::InvalidConfiguration)
    );
    for lanes in [vec![], vec![1], vec![0, 0]] {
        let mut invalid = plan.clone();
        invalid.max_threads = 3;
        invalid.helpers.push(Helper {
            name: "helper".into(),
            cpu: plan.lanes[0].cpu,
            lanes,
        });
        assert_eq!(
            Group::new(invalid).validate(),
            Err(Error::InvalidConfiguration)
        );
    }
    for helper in [false, true] {
        let mut invalid = plan.clone();
        invalid.max_threads = 3;
        if helper {
            invalid.helpers.push(Helper {
                name: "bad\0helper".into(),
                cpu: plan.lanes[0].cpu,
                lanes: vec![0],
            });
        } else {
            invalid.lanes[0].name = "bad\0lane".into();
        }
        assert_eq!(
            Group::new(invalid).validate(),
            Err(Error::InvalidConfiguration)
        );
    }
    let mut invalid = plan.clone();
    invalid.lanes[0].cpu = usize::MAX;
    assert_eq!(
        Group::new(invalid).validate(),
        Err(Error::InvalidConfiguration)
    );
    let mut invalid = plan.clone();
    invalid.max_threads = 3;
    let helper = Helper {
        name: "helper".into(),
        cpu: plan.lanes[0].cpu,
        lanes: vec![0],
    };
    invalid.helpers = vec![helper.clone(), helper];
    assert_eq!(
        Group::new(invalid).validate(),
        Err(Error::InvalidConfiguration)
    );
    let mut empty = plan;
    empty.lanes.clear();
    assert_eq!(
        Group::new(empty).validate(),
        Err(Error::InvalidConfiguration)
    );
}

/// Sibling helper fences progress cooperatively, a drain failure does not
/// skip them, and shards drop only after every sibling fenced.
#[test]
fn helper_independent_resources_fence_cooperatively_before_drop() {
    /// Cross-helper fence-entry, completion, and destruction instrumentation.
    #[derive(Default)]
    struct Shared {
        entered: AtomicUsize,

        completed: AtomicUsize,

        dropped: AtomicUsize,

        /// Wakers of fences waiting for their sibling. A pending fence must
        /// have a wake source; the sibling's entry is that source.
        waiting: Mutex<Vec<std::task::Waker>>,
    }

    /// Factory for lanes and helpers sharing cooperative fence state.
    struct Helpers {
        shared: Arc<Shared>,
    }

    /// Thread-confined helper with independent resources requiring a fence.
    struct Independent {
        shared: Arc<Shared>,

        owner: Rc<thread::ThreadId>,

        fences: usize,
    }

    /// Resource-free lane used to isolate helper-owned fence behavior.
    struct Empty;

    impl Factory for Helpers {
        fn build_lane(&self, _: usize) -> Result<Box<dyn Service>> {
            Ok(Box::new(Empty))
        }

        fn build_helper(&self, _: usize) -> Result<Box<dyn Service>> {
            Ok(Box::new(Independent {
                shared: self.shared.clone(),
                owner: Rc::new(thread::current().id()),
                fences: 0,
            }))
        }
    }

    impl Service for Empty {
        fn start<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
            Box::pin(async { Ok(()) })
        }

        fn poll_budgeted(&mut self, _: &mut Context<'_>, _: usize) -> Result<()> {
            Ok(())
        }

        fn drain<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
            Box::pin(async { Ok(()) })
        }
    }

    impl Service for Independent {
        fn start<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
            Box::pin(async { Ok(()) })
        }

        /// Verify that each helper shard receives a bounded cooperative turn.
        fn poll_budgeted(&mut self, _: &mut Context<'_>, budget: usize) -> Result<()> {
            assert_eq!(budget, 1);
            Ok(())
        }

        /// Fail drain; the fence must still run.
        fn drain<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
            Box::pin(async { Err(Error::Io) })
        }

        /// Require the sibling to enter the fence before completing this one.
        fn fence<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
            self.fences += 1;
            self.shared.entered.fetch_add(1, Ordering::SeqCst);
            for waker in self.shared.waiting.lock().unwrap().drain(..) {
                waker.wake();
            }
            Box::pin(std::future::poll_fn(move |cx| {
                // Each independent owner needs its sibling's fence to run.
                // Sequential helper fencing would deadlock this lifecycle.
                if self.shared.entered.load(Ordering::SeqCst) != 2 {
                    let mut waiting = self.shared.waiting.lock().unwrap();
                    if self.shared.entered.load(Ordering::SeqCst) != 2 {
                        waiting.push(cx.waker().clone());
                        return Poll::Pending;
                    }
                }
                self.shared.completed.fetch_add(1, Ordering::SeqCst);
                Poll::Ready(Ok(()))
            }))
        }
    }

    impl Drop for Independent {
        /// Verify owner-thread destruction only after both fences completed.
        fn drop(&mut self) {
            assert_eq!(*self.owner, thread::current().id());
            assert_eq!(self.fences, 1);
            assert_eq!(self.shared.completed.load(Ordering::SeqCst), 2);
            self.shared.dropped.fetch_add(1, Ordering::SeqCst);
        }
    }
    let shared = Arc::new(Shared::default());
    let mut plan = plan(4);
    plan.lanes.push(plan.lanes[0].clone());
    plan.helpers.push(Helper {
        name: "independent-helpers".into(),
        cpu: plan.lanes[0].cpu,
        lanes: vec![0, 1],
    });
    let mut running = Group::new(plan)
        .spawn(
            Arc::new(Helpers {
                shared: shared.clone(),
            }),
            &test_scope(),
        )
        .unwrap();
    assert_eq!(running.stop(), Err(Error::Io));
    assert_eq!(running.stats().drained, 3);
    assert_eq!(running.stats().done, 3);
    assert_eq!(shared.completed.load(Ordering::SeqCst), 2);
    assert_eq!(shared.dropped.load(Ordering::SeqCst), 2);
}

/// Counts wakes for `drive_local_with` regressions.
#[derive(Default)]
struct DriveWakeCounter(AtomicUsize);

impl DriveWakeCounter {
    fn count(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }
}

impl std::task::Wake for DriveWakeCounter {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// A pending operation does not wake its own task; only its resources do.
#[test]
fn driver_does_not_self_wake() {
    let ready = Cell::new(false);
    let mut driver = drive_local_with(
        Box::pin(std::future::poll_fn(|_| {
            if ready.get() {
                Poll::Ready(Ok::<_, Error>(7))
            } else {
                Poll::Pending
            }
        })),
        None,
        |_| Ok(()),
    );
    let count = Arc::new(DriveWakeCounter::default());
    let waker = Waker::from(count.clone());
    let mut cx = Context::from_waker(&waker);
    assert!(driver.as_mut().poll(&mut cx).is_pending());
    assert_eq!(count.count(), 0);
    ready.set(true);
    assert_eq!(driver.as_mut().poll(&mut cx), Poll::Ready(Ok(7)));
}

/// Backend failures retain their first error without truncating operation completion.
#[test]
fn driver_retains_operation_and_first_backend_error_until_completion() {
    for fail_poll in [false, true] {
        let ready = Cell::new(false);
        let operation = Box::pin(std::future::poll_fn(|_| {
            if ready.get() {
                Poll::Ready(Err::<(), _>(Error::Unavailable))
            } else {
                Poll::Pending
            }
        }));
        let mut future = drive_local_with(operation, None, |_| {
            if fail_poll { Err(Error::Io) } else { Ok(()) }
        });
        let mut cx = Context::from_waker(Waker::noop());
        assert!(future.as_mut().poll(&mut cx).is_pending());
        ready.set(true);
        assert_eq!(
            future.as_mut().poll(&mut cx),
            Poll::Ready(Err(if fail_poll {
                Error::Io
            } else {
                Error::Unavailable
            }))
        );
    }
}

/// An already completed operation preserves its result.
#[test]
fn driver_preserves_ready_value_and_does_not_wait() {
    for result in [Ok(7), Err(Error::Unavailable)] {
        let mut future = drive_local_with(Box::pin(async move { result }), None, |_| Ok(()));
        assert_eq!(
            future
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop())),
            Poll::Ready(result)
        );
    }
}

/// A repeated failure from an expired teardown scope must not wake every
/// subscriber again; otherwise each poll rewakes all lanes and cores spin.
#[test]
fn repeated_failure_does_not_rewake_subscribers() {
    let control = Control::new(&plan(1));
    let counter = Arc::new(DriveWakeCounter::default());
    control.subscribe(&Waker::from(counter.clone()));
    control.fail(Error::DeadlineExceeded);
    control.request_stop(StopReason::Signal);
    assert_eq!(counter.count(), 2);
    for _ in 0..100 {
        control.fail(Error::DeadlineExceeded);
        control.request_stop(StopReason::Signal);
    }
    assert_eq!(counter.count(), 2, "unchanged state must not wake");
    control.close(0);
    assert_eq!(counter.count(), 3);
    assert_eq!(control.result(), Err(Error::DeadlineExceeded));
}

/// Idle lanes and helper shards sleep until woken instead of polling on a
/// fixed cadence. Release v0.23.0 polled each helper shard 64 times per
/// millisecond, which kept a 144-CPU node about 15 cores busy while idle.
#[test]
fn idle_group_sleeps_until_woken() {
    /// Poll counters shared by every service of the group.
    #[derive(Default)]
    struct Polls {
        lanes: AtomicUsize,

        helpers: AtomicUsize,
    }

    /// Factory for services that never have work.
    struct Idle(Arc<Polls>);

    /// Service without work that counts its steady-state polls.
    struct Counting {
        polls: Arc<Polls>,

        helper: bool,
    }

    impl Factory for Idle {
        fn build_lane(&self, _: usize) -> Result<Box<dyn Service>> {
            Ok(Box::new(Counting {
                polls: self.0.clone(),
                helper: false,
            }))
        }

        fn build_helper(&self, _: usize) -> Result<Box<dyn Service>> {
            Ok(Box::new(Counting {
                polls: self.0.clone(),
                helper: true,
            }))
        }
    }

    impl Service for Counting {
        fn start<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
            Box::pin(async { Ok(()) })
        }

        /// Count the poll without finding work or waking anything.
        fn poll_budgeted(&mut self, _: &mut Context<'_>, _: usize) -> Result<()> {
            let polls = if self.helper {
                &self.polls.helpers
            } else {
                &self.polls.lanes
            };
            polls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn drain<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
            Box::pin(async { Ok(()) })
        }
    }
    // Two lanes share one helper thread, as on production nodes.
    let mut plan = plan(4);
    plan.lanes.push(plan.lanes[0].clone());
    plan.helpers.push(Helper {
        name: "idle-helpers".into(),
        cpu: plan.lanes[0].cpu,
        lanes: vec![0, 1],
    });
    let polls = Arc::new(Polls::default());
    let mut running = Group::new(plan)
        .spawn(Arc::new(Idle(polls.clone())), &test_scope())
        .unwrap();
    // Let startup wakes settle before measuring.
    thread::sleep(Duration::from_millis(50));
    let lanes = polls.lanes.load(Ordering::SeqCst);
    let helpers = polls.helpers.load(Ordering::SeqCst);
    thread::sleep(Duration::from_millis(500));
    let lanes = polls.lanes.load(Ordering::SeqCst) - lanes;
    let helpers = polls.helpers.load(Ordering::SeqCst) - helpers;
    // A 1ms polling cadence would show hundreds of polls per service here.
    assert!(lanes <= 4, "idle lanes polled {lanes} times");
    assert!(helpers <= 4, "idle helper shards polled {helpers} times");
    assert_eq!(running.stop(), Ok(()));
}
