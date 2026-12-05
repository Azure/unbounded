//! Interruptions between lifecycle policy checks and reactor wake acknowledgment.
use super::*;
use racer_io::{CancelToken, Reactor, ctx::VirtualClock, exec::Role, ring::WakeHandle};

/// Cancellation-only policy: a lost wake cannot be rescued by a recheck timer.
#[derive(Clone, Default)]
struct CancelScope(CancelToken);

impl Scope for CancelScope {
    type Error = Error;

    fn check(&self) -> Result<()> {
        self.0.check()
    }

    fn cancel_token(&self) -> Option<&CancelToken> {
        Some(&self.0)
    }

    fn recheck_within(&self) -> Option<Duration> {
        None
    }
}

/// Forward every lifecycle wake to the actual reactor handshake under test.
struct ReactorWake(Arc<WakeHandle>);

impl std::task::Wake for ReactorWake {
    fn wake(self: Arc<Self>) {
        self.0.wake();
    }
}

fn reactor() -> Reactor {
    Reactor::new(
        racer_io::Driver::Sim(racer_io::sim::SimOs::new()),
        racer_io::ring::Config::new(8),
        racer_io::WorkerCtx::simulated(&VirtualClock::new(), 1, 1),
    )
    .unwrap()
}

#[derive(Clone, Copy, Debug)]
enum Interrupt {
    None,
    Stop,
    Drain,
    Shutdown,
    Fail,
    Cancel,
    Expire,
}

impl Interrupt {
    /// Publish remotely after the pre-poll check, then acknowledge in reap.
    fn before_reap(self, io: &Reactor, scope: &CancelScope, control: &Control<Error>) {
        assert!(!io.wake_handle().is_pending());
        thread::scope(|threads| {
            threads
                .spawn(|| match self {
                    Self::None => {}
                    Self::Stop => control.request_stop(StopReason::Requested),
                    Self::Drain => control.set_phase(Phase::Drain),
                    Self::Shutdown => control.set_phase(Phase::Shutdown),
                    Self::Fail => control.fail(Error::Io),
                    Self::Cancel => scope.0.cancel(),
                    Self::Expire => scope.0.cancel_with(Error::DeadlineExceeded),
                })
                .join()
                .unwrap();
        });
        assert_eq!(io.wake_handle().is_pending(), !matches!(self, Self::None));
        assert_eq!(io.reap(WORK_BUDGET), Ok(0));
        assert!(
            !io.wake_handle().is_pending(),
            "reap must acknowledge the injected wake, leaving no parking rescue"
        );
        assert!(!io.has_ready());
        assert!(io.next_deadline().is_none());
    }
}

/// Construct the gap service on its owner and give teardown a fresh policy.
struct GapFactory {
    interrupt: Interrupt,
    events: Arc<Mutex<Vec<&'static str>>>,
    done: Option<std::sync::mpsc::Sender<()>>,
    gate: Option<Arc<std::sync::Barrier>>,
}

impl Factory<CancelScope> for GapFactory {
    fn build_lane(&self, _: usize) -> Result<Box<dyn Service<CancelScope>>> {
        Ok(Box::new(GapService {
            io: reactor(),
            scope: CancelScope::default(),
            control: Arc::new(Control::new(1, 0, true)),
            interrupt: self.interrupt,
            events: self.events.clone(),
            done: self.done.clone(),
            gate: self.gate.clone(),
        }))
    }

    fn teardown_scope(&self, _: &CancelScope) -> CancelScope {
        CancelScope::default()
    }
}

/// Idle service whose only possible wake is injected before its resource poll.
struct GapService {
    io: Reactor,
    scope: CancelScope,
    control: Arc<Control<Error>>,
    interrupt: Interrupt,
    events: Arc<Mutex<Vec<&'static str>>>,
    done: Option<std::sync::mpsc::Sender<()>>,
    gate: Option<Arc<std::sync::Barrier>>,
}

impl Service<CancelScope> for GapService {
    fn set_failure_reporter(&mut self, reporter: FailureReporter<Error>) {
        self.control = reporter.control;
    }

    fn waker(&self) -> Result<Waker> {
        Ok(Waker::from(Arc::new(ReactorWake(self.io.wake_handle()))))
    }

    fn parker(&self) -> Box<dyn Park<Error>> {
        Box::new(RescuePark {
            control: self.control.clone(),
            events: self.events.clone(),
        })
    }

    fn start<'a>(&'a mut self, scope: &'a CancelScope) -> Operation<'a, ()> {
        self.scope = scope.clone();
        self.events.lock().unwrap().push("start");
        Box::pin(async { Ok(()) })
    }

    fn poll_budgeted(&mut self, _: &mut Context<'_>, budget: usize) -> Result<()> {
        assert_eq!(budget, WORK_BUDGET);
        self.events.lock().unwrap().push("poll");
        if let Some(gate) = &self.gate {
            gate.wait();
        }
        self.interrupt
            .before_reap(&self.io, &self.scope, &self.control);
        Ok(())
    }

    fn stop_admission(&mut self) -> Result<()> {
        self.events.lock().unwrap().push("stop");
        Ok(())
    }

    fn drain<'a>(&'a mut self, _: &'a CancelScope) -> Operation<'a, ()> {
        self.events.lock().unwrap().push("drain");
        Box::pin(async { Ok(()) })
    }

    fn close(&mut self) -> Result<()> {
        self.events.lock().unwrap().push("close");
        Ok(())
    }

    fn fence<'a>(&'a mut self, _: &'a CancelScope) -> Operation<'a, ()> {
        self.events.lock().unwrap().push("fence");
        Box::pin(async { Ok(()) })
    }

    fn shutdown<'a>(&'a mut self, _: &'a CancelScope) -> Operation<'a, ()> {
        self.events.lock().unwrap().push("shutdown");
        Box::pin(async { Ok(()) })
    }
}

impl Drop for GapService {
    fn drop(&mut self) {
        self.events.lock().unwrap().push("drop");
        if let Some(done) = &self.done {
            done.send(()).unwrap();
        }
    }
}

/// Record an attempted unbounded park and rescue join instead of hanging a test.
struct RescuePark {
    control: Arc<Control<Error>>,
    events: Arc<Mutex<Vec<&'static str>>>,
}

impl Park<Error> for RescuePark {
    fn park(&mut self, timeout: Duration) -> Result<()> {
        assert_eq!(timeout, FOREVER);
        self.events.lock().unwrap().push("park");
        self.control.set_phase(Phase::Shutdown);
        Ok(())
    }
}

/// A stop consumed by reap must finish the lane, not request an unbounded park.
#[test]
fn steady_state_interrupt_before_reap_never_parks_past_stop() {
    for (interrupt, check_scope, expected_next, expected_error) in [
        (Interrupt::Stop, false, Next::Done, None),
        (Interrupt::Drain, false, Next::Done, None),
        (Interrupt::Shutdown, false, Next::Done, None),
        (Interrupt::Fail, false, Next::Done, Some(Error::Io)),
        (Interrupt::Cancel, true, Next::Done, Some(Error::Canceled)),
        (
            Interrupt::Expire,
            true,
            Next::Done,
            Some(Error::DeadlineExceeded),
        ),
        (Interrupt::None, true, Next::Idle, None),
        (Interrupt::None, false, Next::Idle, None),
        (Interrupt::Cancel, false, Next::Idle, None),
        (Interrupt::Expire, false, Next::Idle, None),
    ] {
        let scope = CancelScope::default();
        let control = Arc::new(Control::new(1, 0, true));
        control.check_scope.store(check_scope, Ordering::Relaxed);
        let events = Arc::new(Mutex::new(Vec::new()));
        let factory = GapFactory {
            interrupt,
            events: events.clone(),
            done: None,
            gate: None,
        };
        let mut service = ServiceOwner::new(factory.build_lane(0).unwrap());
        service.attach_reporter(&control);
        let waker = service.waker().unwrap();
        control.subscribe(&waker);
        // Stand in for admitted work sharing this scope, even when the run's
        // own policy ignores it. Cancellation must not silently enable checks.
        let registration = scope.cancel_wait().unwrap();
        registration.register(&waker);
        let turn = Turn::new();
        let lifecycle = lane_lifecycle(service, &factory, 0, scope, &control, turn.clone());
        let mut role = LifecycleRole {
            lifecycle: Box::pin(lifecycle),
            waker,
            park: Box::new(ThreadPark),
            turn,
        };
        let next = role.step().unwrap();
        // Clean up even on regression: never leave a live ServiceOwner to abort
        // during assertion unwinding, and never enter an unbounded park.
        if next != Next::Done {
            control.set_phase(Phase::Shutdown);
            assert_eq!(role.step(), Ok(Next::Done));
        }
        assert_eq!(next, expected_next, "{interrupt:?}, checked={check_scope}");
        assert_eq!(control.result(), expected_error.map_or(Ok(()), Err));
        assert_eq!(control.lock().stats.drained, 1);
        assert_eq!(
            control.stop_reason(),
            matches!(interrupt, Interrupt::Stop).then_some(StopReason::Requested)
        );
        assert_eq!(
            *events.lock().unwrap(),
            [
                "start", "poll", "stop", "drain", "close", "fence", "shutdown", "fence", "drop"
            ]
        );
    }
}

/// The real owned-thread path drains and joins without trying an unbounded park.
#[test]
fn owned_group_joins_when_stop_wake_is_consumed_by_reap() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let (done, dropped) = std::sync::mpsc::channel();
    let gate = Arc::new(std::sync::Barrier::new(2));
    let factory = Arc::new(GapFactory {
        interrupt: Interrupt::Stop,
        events: events.clone(),
        done: Some(done),
        gate: Some(gate.clone()),
    });
    let mut group = Group::new(plan(2));
    group.start(factory, &CancelScope::default()).unwrap();
    // Let start finish before injecting stop, so its rollback cannot wake join.
    gate.wait();
    // Do not let join's phase-change wake rescue the consumed stop wake.
    dropped.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(group.join(), Ok(()));
    assert_eq!(group.stop_reason(), Some(StopReason::Requested));
    assert_eq!(group.stats().drained, 1);
    assert_eq!(group.stats().done, 1);
    assert_eq!(group.stats().coordinators, 0);
    assert_eq!(
        *events.lock().unwrap(),
        [
            "start", "poll", "stop", "drain", "close", "fence", "shutdown", "fence", "drop"
        ]
    );
}

/// Startup observes a consumed interruption without another poll or park.
#[test]
fn startup_interrupt_before_reap_is_rechecked_after_pending_poll() {
    for (interrupt, expected) in [
        (Interrupt::Stop, Poll::Ready(Err(Error::Canceled))),
        (Interrupt::Drain, Poll::Ready(Err(Error::Canceled))),
        (Interrupt::Shutdown, Poll::Ready(Err(Error::Canceled))),
        (Interrupt::Fail, Poll::Ready(Err(Error::Canceled))),
        (Interrupt::Cancel, Poll::Ready(Err(Error::Canceled))),
        (Interrupt::Expire, Poll::Ready(Err(Error::DeadlineExceeded))),
        (Interrupt::None, Poll::Pending),
    ] {
        let io = reactor();
        let scope = CancelScope::default();
        let control = Control::new(1, 0, true);
        let waker = Waker::from(Arc::new(ReactorWake(io.wake_handle())));
        control.subscribe(&waker);
        let polls = Cell::new(0);
        let operation = Box::pin(std::future::poll_fn(|_| {
            polls.set(polls.get() + 1);
            interrupt.before_reap(&io, &scope, &control);
            Poll::Pending
        }));
        let turn = Turn::new();
        let mut driven = Box::pin(drive(operation, &scope, &control, true, &turn));
        assert_eq!(
            driven.as_mut().poll(&mut Context::from_waker(&waker)),
            expected,
            "{interrupt:?}"
        );
        assert_eq!(polls.get(), 1);
        assert_eq!(turn.wait.get(), FOREVER);
    }
}

/// A consumed teardown cancellation is diagnosed, never used to abandon work.
#[test]
fn teardown_interrupt_before_reap_preserves_pending_operation() {
    for (interrupt, expected) in [
        (Interrupt::Cancel, Error::Canceled),
        (Interrupt::Expire, Error::DeadlineExceeded),
    ] {
        let io = reactor();
        let scope = CancelScope::default();
        let control = Control::new(1, 0, true);
        let waker = Waker::from(Arc::new(ReactorWake(io.wake_handle())));
        control.subscribe(&waker);
        let registration = scope.cancel_wait().unwrap();
        registration.register(&waker);
        let ready = Cell::new(false);
        let operation = Box::pin(std::future::poll_fn(|_| {
            if ready.get() {
                Poll::Ready(Ok(()))
            } else {
                interrupt.before_reap(&io, &scope, &control);
                Poll::Pending
            }
        }));
        let turn = Turn::new();
        let mut driven = Box::pin(drive(operation, &scope, &control, false, &turn));
        let mut cx = Context::from_waker(&waker);
        assert_eq!(driven.as_mut().poll(&mut cx), Poll::Pending);
        assert_eq!(control.result(), Err(expected));
        ready.set(true);
        assert_eq!(driven.as_mut().poll(&mut cx), Poll::Ready(Ok(())));
        assert_eq!(control.result(), Err(expected));
    }
}
