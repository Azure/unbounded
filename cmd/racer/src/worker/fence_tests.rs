//! Joined application/runtime fences share one resource turn per parent poll.
use super::*;
use crate::admission::ResourceClass;
use crate::security::{CryptoCompletion, CryptoInput, CryptoJob, CryptoOutcome};
use racer_crypto::identity::KeyPurpose;
use racer_io::scoped::SubmissionKind;
use racer_wire::control::CacheId;
use std::cell::Cell;

#[derive(Clone)]
struct Inner {
    self_wakes: usize,
    ready: Rc<Cell<bool>>,
    finished: Rc<Cell<bool>>,
    result: Result<()>,
}

impl Inner {
    fn new(self_wakes: usize, ready: bool, result: Result<()>) -> Self {
        Self {
            self_wakes,
            ready: Rc::new(Cell::new(ready)),
            finished: Rc::default(),
            result,
        }
    }
}

impl Service<RequestScope> for Inner {
    fn start<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn poll_budgeted(&mut self, _: &mut Context<'_>, _: usize) -> Result<()> {
        Ok(())
    }

    fn drain<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn fence<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
        Box::pin(std::future::poll_fn(|cx| {
            if self.self_wakes != 0 {
                self.self_wakes -= 1;
                cx.waker().wake_by_ref();
                Poll::Pending
            } else if self.ready.get() {
                self.finished.set(true);
                Poll::Ready(self.result)
            } else {
                Poll::Pending
            }
        }))
    }

    fn shutdown<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
        Box::pin(async { Ok(()) })
    }
}

fn fixture(
    env: &racer_io::Env,
    inner: &Inner,
    scope: &RequestScope,
) -> (IoService, CryptoPort, racer_io::Reactor) {
    let limits = crate::test_support::cluster::config(false).limits;
    let (port, engine) = security::pair(WorkerId(0), 1, limits.queue_entries);
    let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(limits)));
    let reactor = Rc::new(Reactor::new(admission.clone(), env));
    // The scoped operation API exposes its ring to the constructor. Obtain a
    // diagnostic handle without adding a test-only API or submitting any I/O.
    let mut get_ring = reactor.run(
        scope,
        None,
        SubmissionKind::OtherIo,
        |io, _| std::future::ready(Ok(io.clone())),
        |_| None,
    );
    let Poll::Ready(Ok(ring)) = get_ring
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    else {
        panic!("initialize fence test reactor");
    };
    drop(get_ring);
    (
        IoService {
            runtime: WorkerRuntime {
                reactor,
                admission,
                crypto: Rc::new(CryptoClient::new(port)),
            },
            built: Ok(Box::new(inner.clone())),
            reporter: None,
        },
        engine,
        ring,
    )
}

fn assert_self_waking_fences(env: &racer_io::Env) {
    for pending_turns in [0, 1, 3] {
        for result in [Ok(()), Err(Error::InvalidRequest)] {
            let scope = lifecycle_scope(&env.ctx.clock).unwrap();
            let inner = Inner::new(pending_turns, true, result);
            let (mut service, _engine, ring) = fixture(env, &inner, &scope);
            service.close().unwrap();
            let waker = service.waker().unwrap();
            let mut cx = Context::from_waker(&waker);
            let mut parker = service.parker();
            let mut fence = service.fence(&scope);
            let mut lost_wakes = 0;
            for _ in 0..pending_turns {
                assert!(fence.as_mut().poll(&mut cx).is_pending());
                if !ring.wake_handle().is_pending() {
                    lost_wakes += 1;
                    // Rescue before parking: the unfixed driver must fail an
                    // assertion, not leave this test blocked in the kernel.
                    ring.wake_handle().wake();
                }
                let waits = ring.stats().enters.waits;
                parker.park(Duration::from_secs(60)).unwrap();
                assert_eq!(ring.stats().enters.waits, waits);
            }
            assert_eq!(fence.as_mut().poll(&mut cx), Poll::Ready(result));
            drop(fence);
            assert!(inner.finished.get());
            assert_eq!(ring.in_flight(), 0);
            assert_eq!(lost_wakes, 0, "joined fence erased an inner self-wake");
        }
    }
}

#[test]
fn simulated_self_waking_inner_fences_keep_the_lane_notified() {
    let clock = racer_io::SimClock::new(4759421752);
    let env = racer_io::Env::new(
        racer_io::Driver::Sim(racer_io::sim::SimOs::new()),
        clock.ctx(0),
    );
    assert_self_waking_fences(&env);
}

#[test]
fn kernel_self_waking_inner_fences_skip_parking() {
    let env = racer_io::Env::host();
    if crate::test_support::enrollment::reactor(&env).is_none() {
        return;
    }
    assert_self_waking_fences(&env);
}

fn submit_crypto(service: &IoService, env: &racer_io::Env, scope: &RequestScope) {
    let cache = CacheId(crate::test_support::security::CACHE.into());
    let admission = &service.runtime.admission;
    let input = CryptoInput::Encrypt {
        page_size: racer_wire::object::PageSize::DEFAULT,
        page: crate::model::PageId {
            version: crate::model::ObjectVersion {
                object: crate::model::ObjectId {
                    cache: cache.clone(),
                    key: crate::model::CacheKey([0; 32]),
                },
                etag: crate::model::StrongEtag::test_value("fence"),
            },
            number: crate::model::PageNumber(0),
        },
        plaintext: crate::memory::BufferPool::new(admission.clone())
            .plaintext(
                admission
                    .reserve(Some(&cache), ResourceClass::Plaintext, 1)
                    .unwrap(),
                1,
            )
            .unwrap(),
        ciphertext: crate::memory::fixture_encrypt_output(
            admission,
            admission
                .reserve(Some(&cache), ResourceClass::Ciphertext, 17)
                .unwrap(),
        ),
    };
    let keys = crate::test_support::security::keys(env);
    let key = keys.active(&cache, KeyPurpose::Page).unwrap();
    let mut operation = service.runtime.crypto.execute(input, key, scope);
    assert!(
        operation
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    drop(operation);
    assert_eq!(service.runtime.crypto.outstanding(), 1);
}

#[test]
fn joined_fences_retain_independent_crypto_io_and_inner_owners() {
    for inner_first in [false, true] {
        for inner_result in [Ok(()), Err(Error::InvalidRequest)] {
            for backend_failure in [false, true] {
                let clock = racer_io::SimClock::new(4759421752);
                let os = racer_io::sim::SimOs::new();
                let env = racer_io::Env::new(racer_io::Driver::Sim(os.clone()), clock.ctx(0));
                let scope = lifecycle_scope(&env.ctx.clock).unwrap();
                let inner = Inner::new(0, inner_first, inner_result);
                let (mut service, mut engine, ring) = fixture(&env, &inner, &scope);
                let crypto = service.runtime.crypto.clone();
                let admission = service.runtime.admission.clone();
                submit_crypto(&service, &env, &scope);
                let mut cx = Context::from_waker(Waker::noop());
                let Poll::Ready(Ok(Some(job))) = engine.poll_job(&mut cx) else {
                    panic!("accepted crypto job");
                };
                let (local, _peer) = os.socket_pair();
                let lease = Rc::new(());
                let reactor = service.runtime.reactor.clone();
                let mut receive = reactor.recv(Rc::new(local), vec![0; 8], lease.clone(), &scope);
                assert!(receive.as_mut().poll(&mut cx).is_pending());
                assert_eq!(ring.in_flight(), 1);
                assert_eq!(Rc::strong_count(&lease), 2);
                service.close().unwrap();
                let waker = service.waker().unwrap();
                let mut cx = Context::from_waker(&waker);
                // A permanently failing driver must still poll and retain the
                // complete joined fence. Inject at the shared driver wrapper.
                let mut fence = drive_local_with(service.fence(&scope), None, |_| {
                    if backend_failure {
                        Err(Error::Io)
                    } else {
                        Ok(())
                    }
                });
                assert!(fence.as_mut().poll(&mut cx).is_pending());
                assert_eq!(ring.in_flight(), 1, "runtime drain queued I/O cancellation");
                // Cancellation and abandoning delivery cannot bypass either
                // independent resource owner, even after the inner fence fails.
                scope.cancel().unwrap();
                drop(receive);
                assert_eq!(Rc::strong_count(&lease), 2);
                for _ in 0..3 {
                    assert!(fence.as_mut().poll(&mut cx).is_pending());
                }
                assert_eq!(inner.finished.get(), inner_first);
                assert_eq!(
                    ring.in_flight(),
                    0,
                    "inner pending/error must not skip I/O fencing"
                );
                assert_eq!(Rc::strong_count(&lease), 1);
                assert_eq!(crypto.outstanding(), 1, "held crypto job is not fenced");
                assert!(admission.used(ResourceClass::Plaintext) > 0);
                let CryptoJob {
                    input, key, permit, ..
                } = job;
                assert!(
                    engine
                        .complete(CryptoCompletion {
                            outcome: CryptoOutcome::Failed {
                                input,
                                error: Error::Canceled
                            },
                            permit,
                            _key: key,
                        })
                        .is_ok()
                );
                if !inner_first {
                    assert!(fence.as_mut().poll(&mut cx).is_pending());
                    assert_eq!(
                        crypto.outstanding(),
                        0,
                        "pending inner must not block crypto reap"
                    );
                    assert!(!inner.finished.get());
                    inner.ready.set(true);
                    waker.wake_by_ref();
                }
                let expected = if backend_failure {
                    Err(Error::Io)
                } else {
                    inner_result
                };
                assert_eq!(fence.as_mut().poll(&mut cx), Poll::Ready(expected));
                drop(fence);
                assert!(inner.finished.get());
                assert_eq!(crypto.outstanding(), 0);
                assert_eq!(admission.used(ResourceClass::Plaintext), 0);
                assert_eq!(admission.used(ResourceClass::Ciphertext), 0);
            }
        }
    }
}
