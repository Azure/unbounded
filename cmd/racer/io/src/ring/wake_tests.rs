//! Deterministic sleep-handshake interleavings. The eventfd-only tests also
//! exercise real writes on hosts that cannot create an io_uring.
use super::*;
use crate::{ctx::VirtualClock, sim::SimOs};
use std::time::Duration;

fn event_wake() -> WakeHandle {
    // SAFETY: eventfd returns a fresh descriptor or fails.
    let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    assert!(fd >= 0);
    // SAFETY: the descriptor was just created and is uniquely owned.
    WakeHandle::new(Some(unsafe { OwnedFd::from_raw_fd(fd) }))
}

fn counter(wake: &WakeHandle) -> u64 {
    let fd = wake.eventfd.as_ref().unwrap().as_raw_fd();
    let mut value = 0u64;
    // SAFETY: nonblocking read into a local u64.
    let read = unsafe { libc::read(fd, (&mut value as *mut u64).cast(), 8) };
    if read != 8 {
        assert_eq!(read, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EAGAIN)
        );
        return 0;
    }
    value
}

fn simulated(clock: &VirtualClock) -> Reactor {
    Reactor::new(
        Driver::Sim(SimOs::new()),
        Config::new(8),
        WorkerCtx::simulated(clock, 1, 1),
    )
    .unwrap()
}

#[test]
fn running_wakes_notify_without_eventfd_writes() {
    let wake = event_wake();
    for _ in 0..1024 {
        wake.wake();
    }
    assert!(wake.is_pending());
    assert_eq!(counter(&wake), 0);
    // A wake preceding the sleep commitment prevents sleep altogether.
    assert!(wake.prepare_park().is_none());
    wake.begin_turn();
    assert!(!wake.is_pending());
    assert_eq!(wake.state.load(Ordering::Acquire), WakeHandle::RUNNING);
}

#[test]
fn parked_wakes_write_once_and_coalesce_until_the_next_turn() {
    let wake = event_wake();
    for _ in 0..3 {
        let parked = wake.prepare_park().unwrap();
        for _ in 0..1024 {
            wake.wake();
        }
        assert_eq!(counter(&wake), 1);
        drop(parked);
        assert!(
            wake.is_pending(),
            "returning from wait must preserve a wake"
        );
        wake.wake();
        assert_eq!(counter(&wake), 0);
        assert!(wake.prepare_park().is_none());
        wake.begin_turn();
    }
}

#[test]
fn wake_after_wait_returns_is_memory_only() {
    let wake = event_wake();
    drop(wake.prepare_park().unwrap());
    wake.wake();
    assert!(wake.is_pending());
    assert_eq!(counter(&wake), 0);
}

#[test]
fn delayed_old_signal_cannot_clear_a_new_notification() {
    let wake = event_wake();
    let parked = wake.prepare_park().unwrap();
    // Pause a producer between wake's RMW and its eventfd write. Meanwhile
    // the owner times out, starts another turn, and receives another wake.
    assert_eq!(
        wake.state.swap(WakeHandle::NOTIFIED, Ordering::AcqRel),
        WakeHandle::PARKED
    );
    drop(parked);
    wake.begin_turn();
    wake.wake();
    wake.signal();
    wake.drain();
    assert_eq!(counter(&wake), 0);
    assert!(wake.is_pending());
    assert!(wake.prepare_park().is_none());
    wake.begin_turn();
    assert!(!wake.is_pending());
}

#[test]
fn delayed_signal_in_a_later_park_is_only_a_spurious_completion() {
    let wake = event_wake();
    let first = wake.prepare_park().unwrap();
    assert_eq!(
        wake.state.swap(WakeHandle::NOTIFIED, Ordering::AcqRel),
        WakeHandle::PARKED
    );
    drop(first);
    wake.begin_turn();
    let second = wake.prepare_park().unwrap();
    wake.signal();
    assert_eq!(counter(&wake), 1);
    drop(second);
    assert!(!wake.is_pending());
    assert_eq!(wake.state.load(Ordering::Acquire), WakeHandle::RUNNING);
}

#[test]
fn wake_cqe_during_reap_does_not_acknowledge_a_new_notification() {
    struct NotifyOnChoice(Rc<RefCell<Option<Arc<WakeHandle>>>>);
    impl crate::ctx::ChoiceSource for NotifyOnChoice {
        fn next_u64(&mut self) -> u64 {
            if let Some(wake) = self.0.borrow_mut().take() {
                wake.wake();
            }
            0
        }
    }
    let notify = Rc::new(RefCell::new(None));
    let os = SimOs::with_choices(NotifyOnChoice(notify.clone()));
    let clock = VirtualClock::new();
    let reactor = Reactor::new(
        Driver::Sim(os),
        Config::new(8),
        WorkerCtx::simulated(&clock, 1, 1),
    )
    .unwrap();
    // Two harmless invalid-fd polls provide ignored CQEs and one scheduling
    // choice inside run_turn. That choice issues a new wake after begin_turn
    // but before reap drains the older WAKE_TAG completion.
    for tag in [STOP_TAG, WAKE_TAG] {
        Reactor::push(
            &mut reactor.state(),
            tag,
            &Op::Poll {
                fd: -1,
                mask: libc::POLLIN as u32,
                multi: false,
            },
            false,
        )
        .unwrap();
    }
    *notify.borrow_mut() = Some(reactor.wake_handle());
    assert_eq!(reactor.reap(8).unwrap(), 2);
    assert!(reactor.wake_handle().is_pending());
    assert!(reactor.has_ready());
    reactor.reap(8).unwrap();
    assert!(!reactor.has_ready());
}

#[test]
fn concurrent_parked_producers_coalesce_one_eventfd_write() {
    let wake = Arc::new(event_wake());
    let parked = wake.prepare_park().unwrap();
    let start = std::sync::Barrier::new(8);
    std::thread::scope(|threads| {
        let start = &start;
        for _ in 0..8 {
            let wake = wake.clone();
            threads.spawn(move || {
                start.wait();
                wake.wake();
            });
        }
    });
    assert_eq!(counter(&wake), 1);
    drop(parked);
    assert!(wake.is_pending());
}

#[test]
fn wait_error_and_unwind_restore_running_without_erasing_wakes() {
    fn fail(wake: &WakeHandle, notify: bool) -> Result<()> {
        let _parked = wake.prepare_park().unwrap();
        if notify {
            wake.wake();
        }
        Err(Error::Os(libc::EBADF))
    }

    for notify in [false, true] {
        let wake = event_wake();
        assert_eq!(fail(&wake, notify), Err(Error::Os(libc::EBADF)));
        assert_eq!(wake.is_pending(), notify);
        assert_eq!(counter(&wake), u64::from(notify));
        wake.begin_turn();
        let panic = std::panic::catch_unwind(|| {
            let _parked = wake.prepare_park().unwrap();
            if notify {
                wake.wake();
            }
            panic!("wait panicked");
        });
        assert!(panic.is_err());
        assert_eq!(wake.is_pending(), notify);
        assert_eq!(counter(&wake), u64::from(notify));
        wake.begin_turn();
        wake.wake();
        assert_eq!(counter(&wake), 0);
    }
}

#[test]
fn remote_wake_after_commit_signals_before_wait_begins() {
    let wake = Arc::new(event_wake());
    let parked = wake.prepare_park().unwrap();
    let remote = wake.clone();
    std::thread::spawn(move || remote.wake()).join().unwrap();
    // Even if the producer finishes before the owner enters the kernel, its
    // eventfd remains readable. No check-then-sleep gap can lose this wake.
    assert_eq!(counter(&wake), 1);
    drop(parked);
    assert!(wake.is_pending());
}

#[test]
fn simulated_pending_wake_prevents_time_advance_and_does_not_spin() {
    let clock = VirtualClock::new();
    let reactor = simulated(&clock);
    let wake = reactor.wake_handle();
    let start = clock.now();
    let deadline = start + Duration::from_secs(1);
    wake.wake();
    assert!(reactor.has_ready());
    reactor.park(Some(deadline)).unwrap();
    assert_eq!(clock.now(), start);
    assert!(reactor.has_ready(), "park must not consume owner work");
    reactor.reap(0).unwrap();
    assert!(!reactor.has_ready());
    reactor.park(Some(deadline)).unwrap();
    assert_eq!(clock.now(), deadline);
    assert_eq!(wake.state.load(Ordering::Acquire), WakeHandle::RUNNING);
    // An expired/zero timeout never leaves the endpoint parked either.
    reactor.park(Some(deadline)).unwrap();
    assert_eq!(wake.state.load(Ordering::Acquire), WakeHandle::RUNNING);
}

#[test]
fn simulated_wait_error_restores_running() {
    let clock = VirtualClock::new();
    let reactor = simulated(&clock);
    // The monotonic deadline is valid, but advancing wall time would
    // overflow. This makes the backend fail after prepare_park succeeds.
    clock
        .set_wall_time(std::time::UNIX_EPOCH + Duration::from_secs(i64::MAX as u64))
        .unwrap();
    assert_eq!(
        reactor.park(Some(clock.now() + Duration::from_secs(1))),
        Err(Error::InvalidInput)
    );
    let wake = reactor.wake_handle();
    assert_eq!(wake.state.load(Ordering::Acquire), WakeHandle::RUNNING);
    wake.wake();
    assert!(reactor.has_ready());
    reactor.reap(1).unwrap();
    assert!(!reactor.has_ready());
}

#[test]
fn notifications_delivered_during_reap_survive_until_the_next_turn() {
    struct Notify(Arc<WakeHandle>);
    impl std::task::Wake for Notify {
        fn wake(self: Arc<Self>) {
            self.0.wake();
        }
    }
    let clock = VirtualClock::new();
    let reactor = simulated(&clock);
    let wake = reactor.wake_handle();
    let deadline = clock.now() + Duration::from_secs(1);
    let mut sleep = reactor.sleep_until(deadline);
    let waker = Waker::from(Arc::new(Notify(wake.clone())));
    assert!(
        Pin::new(&mut sleep)
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );
    reactor.park(Some(deadline)).unwrap();
    reactor.reap(1).unwrap();
    assert!(
        reactor.has_ready(),
        "the timer's owner was woken during reap"
    );
    reactor.reap(1).unwrap();
    assert!(!reactor.has_ready());
}

#[test]
fn stopped_and_dropped_reactors_do_not_leave_handles_parked() {
    let clock = VirtualClock::new();
    let reactor = simulated(&clock);
    let wake = reactor.wake_handle();
    reactor.stop();
    reactor
        .park(Some(clock.now() + Duration::from_secs(1)))
        .unwrap();
    assert_eq!(wake.state.load(Ordering::Acquire), WakeHandle::RUNNING);
    reactor.shutdown(clock.now()).unwrap();
    drop(reactor);
    wake.wake();
    assert!(wake.is_pending());
    assert_eq!(wake.state.load(Ordering::Acquire), WakeHandle::NOTIFIED);
}

#[test]
fn shutdown_timeout_is_not_a_fence_and_retry_can_finish_after_a_wake() {
    let clock = VirtualClock::new();
    let os = SimOs::new();
    let reactor = Reactor::new(
        Driver::Sim(os.clone()),
        Config::new(8),
        WorkerCtx::simulated(&clock, 1, 1),
    )
    .unwrap();
    let (_left, right) = os.socket_pair();
    let mut recv = reactor.recv(Rc::new(right), vec![0; 1], (), &OpCtx::none());
    assert!(
        Pin::new(&mut recv)
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    let wake = reactor.wake_handle();
    wake.wake();
    assert_eq!(reactor.shutdown(clock.now()), Err(Error::DeadlineExceeded));
    assert_eq!(reactor.in_flight(), 1);
    assert!(wake.is_pending());
    reactor
        .shutdown(clock.now() + Duration::from_secs(1))
        .unwrap();
    assert_eq!(reactor.in_flight(), 0);
    assert_eq!(wake.state.load(Ordering::Acquire), WakeHandle::RUNNING);
    assert_eq!(
        Pin::new(&mut recv)
            .poll(&mut Context::from_waker(Waker::noop()))
            .map(|r| r.map(|_| ())),
        Poll::Ready(Err(Error::Canceled))
    );
}

#[test]
fn kernel_running_notifications_clear_without_a_wake_cqe() {
    let Some(reactor) = tests::kernel(8) else {
        return;
    };
    reactor.reap(16).unwrap();
    let before = reactor.stats().enters;
    let wake = reactor.wake_handle();
    for _ in 0..1024 {
        wake.wake();
    }
    assert_eq!(counter(&wake), 0);
    assert!(reactor.has_ready());
    reactor.reap(16).unwrap();
    assert!(!wake.is_pending());
    let after = reactor.stats().enters;
    assert_eq!(after.submits, before.submits);
    assert_eq!(after.waits, before.waits);
}

#[test]
fn kernel_timeout_and_zero_wait_restore_running() {
    let Some(reactor) = tests::kernel(8) else {
        return;
    };
    let wake = reactor.wake_handle();
    for duration in [Duration::ZERO, Duration::from_millis(1)] {
        reactor.park(Some(reactor.now() + duration)).unwrap();
        assert_eq!(wake.state.load(Ordering::Acquire), WakeHandle::RUNNING);
        wake.wake();
        assert_eq!(counter(&wake), 0);
        reactor.reap(16).unwrap();
        assert!(!wake.is_pending());
    }
}

#[test]
fn kernel_stopped_reactor_rearms_the_wake_poll_before_parking() {
    let Some(reactor) = tests::kernel(8) else {
        return;
    };
    reactor.reap(16).unwrap();
    reactor.stop();
    // As in the existing full-SQ re-arm test, force the bookkeeping state
    // of a poll that finished without MORE. Stopping must not suppress it.
    reactor.state().wake_armed = false;
    reactor.park(Some(reactor.now())).unwrap();
    assert!(reactor.state().wake_armed);
    assert_eq!(
        reactor.wake_handle().state.load(Ordering::Acquire),
        WakeHandle::RUNNING
    );
}

#[test]
fn kernel_notified_park_submits_operations_without_waiting() {
    let Some(reactor) = tests::kernel(8) else {
        return;
    };
    reactor.reap(16).unwrap();
    let (left, _right) = std::os::unix::net::UnixStream::pair().unwrap();
    let mut send = reactor.send(Rc::new(Descriptor::from(left)), vec![1], (), &OpCtx::none());
    assert!(
        Pin::new(&mut send)
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    reactor.wake_handle().wake();
    let before = reactor.stats().enters;
    reactor.park(None).unwrap();
    let after = reactor.stats().enters;
    assert_eq!(after.submits, before.submits + 1);
    assert_eq!(after.waits, before.waits);
    assert!(reactor.has_ready());
    let result = crate::exec::LocalExecutor::new(Some(reactor.wake_handle()))
        .block_on(&reactor, send)
        .unwrap()
        .unwrap();
    assert_eq!(result.bytes, 1);
}
