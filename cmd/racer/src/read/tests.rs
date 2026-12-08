use super::*;
use crate::admission::ResourceClass;
use crate::model::AttemptId;
use racer_wire::control::CacheId;

mod fill;

/// Keep a live cache graph for mailbox admission tests without activating listeners.
pub(super) fn admission_coordinator(env: &racer_io::Env) -> (Rc<Coordinator>, impl Sized) {
    let f = fill::fixture(env);
    let (local, endpoint, _) = f.read_graph(
        env,
        Rc::new(f.fill.clone()),
        &f.membership,
        fill::ReadGraphSettings {
            name: "admission-mailbox",
            snapshots: 4,
            metadata: 16,
            window: 1,
            stall: std::time::Duration::from_secs(10),
            seed: None,
        },
    );
    (local, (endpoint, f))
}
mod hot_reads;
mod passthrough;
mod peer_copies;
mod persist_policy;
mod prefetch;
mod remote;

pub(crate) fn page(byte: u8) -> crate::memory::PageResult {
    use crate::memory::CiphertextBytes;
    use crate::memory::CiphertextPage;
    use crate::memory::VerifiedBytes;
    use crate::memory::VerifiedPage;
    use crate::model::*;
    use std::sync::Arc;
    let admission = flow_control::Quotas::new(crate::admission::AdmissionPolicy::new(
        crate::test_support::cluster::config(false).limits,
    ));
    let page = PageId {
        version: ObjectVersion {
            object: ObjectId {
                cache: CacheId("cache".into()),
                key: CacheKey([byte; 32]),
            },
            etag: StrongEtag::test_value("v1"),
        },
        number: PageNumber(0),
    };
    crate::memory::PageResult {
        metadata: ObjectMetadata {
            version: page.version.clone(),
            length: 1,
            content_type: None,
            expires_at: ExpiresAt::from_system_time(std::time::UNIX_EPOCH).unwrap(),
        },
        plaintext: VerifiedPage {
            inner: Arc::new(VerifiedBytes {
                page: page.clone(),
                storage: crate::memory::fixture_plaintext(&admission, None, &[byte]),
            }),
        },
        ciphertext: CiphertextPage {
            pinned: true,
            provenance: None,
            inner: Arc::new(CiphertextBytes {
                pins: Default::default(),
                envelope: PageEnvelope {
                    page_size: racer_wire::object::PageSize::DEFAULT,
                    cipher: crate::model::PageCipher::Xaes256Gcm,
                    page,
                    key_id: key_id_from_generation(1, 1).unwrap(),
                    nonce: Nonce([0; 24]),
                    plaintext_length: 1,
                    ciphertext_length: 17,
                },
                storage: crate::memory::fixture_ciphertext_storage(&admission, None, &[0; 17]),
            }),
        },
    }
}
#[test]
fn racer_capacity_and_reservation_errors_are_preserved() {
    use crate::drivers::*;
    let queue = Rc::new(DriverQueue::new(1024));
    let permits: Vec<_> = (0..1024).map(|_| queue.reserve().unwrap()).collect();
    assert_eq!(queue.pending(), 1024);
    assert!(matches!(
        queue.reserve().map_err(Error::from),
        Err(Error::Overloaded)
    ));
    drop(permits);
    assert_eq!(queue.pending(), 0);
}
#[test]
fn detached_operation_errors_release_capacity() {
    use crate::drivers::*;
    let queue = Rc::new(DriverQueue::new(1024));
    queue
        .reserve()
        .unwrap()
        .submit_detached(async { Err::<(), _>(Error::Io) });
    queue.poll(
        &mut std::task::Context::from_waker(futures::task::noop_waker_ref()),
        1,
    );
    assert_eq!(queue.pending(), 0);
}
#[test]
fn remote_budget_uses_attempts_and_never_restores_them() {
    let now = racer_io::Clock::host().now();
    let scope = RequestScope::host(
        crate::model::RequestId([1; 16]),
        now + std::time::Duration::from_secs(60),
    )
    .unwrap();
    let mut route = crate::topology::RouteBudget {
        membership: racer_wire::control::MembershipVersion(1),
        request: scope.request,
        attempt: AttemptId([2; 16]),
        destination: racer_wire::control::NodeId("destination".into()),
        remaining_attempts: 0,
        deadline: scope.deadline,
    };
    let mut budget = inherited_budget(&route, &scope).unwrap();
    assert_eq!(
        budget.begin_attempt(now, scope.deadline.0),
        Err(racer_core::read::Error::Unavailable)
    );
    route.remaining_attempts = 3;
    route.deadline.0 = now + std::time::Duration::from_secs(5);
    let mut budget = inherited_budget(&route, &scope).unwrap();
    assert_eq!(
        budget.begin_attempt(now, scope.deadline.0),
        Ok(route.deadline.0)
    );
    assert_eq!(budget.remaining_attempts(), 2);
}
#[test]
fn peer_failures_are_not_copy_misses() {
    assert!(matches!(
        peer_error(Error::NotFound),
        Ok(PeerResponse::NotFound)
    ));
    assert!(matches!(
        peer_error(Error::VersionUnavailable),
        Ok(PeerResponse::VersionUnavailable)
    ));
    assert!(matches!(
        peer_error(Error::OriginRejected),
        Ok(PeerResponse::OriginRejected)
    ));
    assert!(matches!(
        peer_error(Error::Unauthorized),
        Err(Error::Unauthorized)
    ));
    assert!(matches!(
        peer_error(Error::OriginForbidden),
        Ok(PeerResponse::OriginForbidden)
    ));
    assert!(matches!(
        peer_error(Error::Overloaded),
        Ok(PeerResponse::Overloaded)
    ));
    assert!(matches!(
        peer_error(Error::CorruptRecord),
        Err(Error::CorruptRecord)
    ));
}

mod flight {
    use crate::admission::AdmissionPolicy;
    use crate::admission::ResourceClass;
    use crate::error::Error;
    use crate::memory::AcquiredPage;
    use crate::memory::PageResult;
    use crate::model::CacheKey;
    use crate::model::ObjectId;
    use crate::model::ObjectVersion;
    use crate::model::PageId;
    use crate::model::PageNumber;
    use crate::model::StrongEtag;
    use crate::read::flight::*;
    use crate::runtime::RequestScope;
    use crate::security::OriginContext;
    use racer_wire::control::CacheId;
    use std::future::Future;
    use std::rc::Rc;
    use std::task::Context;
    use std::task::Poll;
    use std::task::Waker;
    use std::time::Duration;
    use std::time::Instant;

    fn metric_lease() -> crate::telemetry::primitives::Lease {
        crate::telemetry::Metrics::default()
            .lease(crate::telemetry::Gauge::ActiveFills)
            .unwrap()
    }

    /// Flights whose admission allows `flights` concurrent flights.
    fn flights_with(env: &racer_io::Env, flights: usize, limits: FlightLimits) -> Rc<Flights> {
        let mut admission = crate::test_support::cluster::config(false).limits;
        admission.flights = std::num::NonZeroUsize::new(flights).unwrap();
        Rc::new(
            Flights::with_limits(
                Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(admission))),
                crate::test_support::availability(env),
                limits,
                env.ctx.clock.clone(),
                Rc::new(crate::drivers::DriverQueue::new(1024)),
                crate::test_support::timers(env),
            )
            .unwrap(),
        )
    }

    fn flights(env: &racer_io::Env) -> Rc<Flights> {
        flights_with(
            env,
            crate::test_support::cluster::config(false)
                .limits
                .flights
                .get(),
            FlightLimits {
                waiters_per_flight: 64,
            },
        )
    }

    fn scope(env: &racer_io::Env) -> RequestScope {
        RequestScope::on(
            &env.ctx.clock,
            crate::model::RequestId([0; 16]),
            env.ctx.clock.now() + Duration::from_secs(60),
        )
        .unwrap()
    }

    fn origin() -> OriginContext {
        OriginContext {
            object: test_page().version.object,
            metadata: None,
            authorization: None,
        }
    }

    fn budget() -> AcquisitionBudget {
        AcquisitionBudget::new(Instant::now() + Duration::from_secs(60), 3)
    }

    fn page(number: u64) -> PageId {
        let mut page = test_page();
        page.number = PageNumber(number);
        page
    }

    fn test_page() -> PageId {
        PageId {
            version: ObjectVersion {
                object: ObjectId {
                    cache: CacheId(crate::test_support::security::CACHE.into()),
                    key: CacheKey([0; 32]),
                },
                etag: StrongEtag::test_value("v1"),
            },
            number: PageNumber(0),
        }
    }

    /// Start a new flight for `page`.
    fn start(
        flights: &Rc<Flights>,
        page: PageId,
        scope: &RequestScope,
    ) -> (FlightLeader, FlightWaiter) {
        match flights.join(page, &origin(), scope, &budget()).unwrap() {
            Joined::Lead(leader, waiter) => (leader, waiter),
            Joined::Waiter(_) => panic!("expected a new flight"),
        }
    }

    /// Join the running flight for `page`.
    fn follow(flights: &Rc<Flights>, page: PageId, scope: &RequestScope) -> FlightWaiter {
        match flights.join(page, &origin(), scope, &budget()).unwrap() {
            Joined::Waiter(waiter) => waiter,
            Joined::Lead(..) => panic!("expected the running flight"),
        }
    }

    fn poll<F: Future + ?Sized>(future: std::pin::Pin<&mut F>) -> Poll<F::Output> {
        future.poll(&mut Context::from_waker(Waker::noop()))
    }

    fn wait(waiter: &mut FlightWaiter) -> Poll<FlightResult> {
        poll(std::pin::pin!(waiter.wait()))
    }

    fn result(flights: &Flights, page: PageId) -> PageResult {
        use crate::memory::CiphertextBytes;
        use crate::memory::CiphertextPage;
        use crate::memory::VerifiedBytes;
        use crate::memory::VerifiedPage;
        use crate::model::ExpiresAt;
        use crate::model::Nonce;
        use crate::model::ObjectMetadata;
        use crate::model::PageEnvelope;
        use std::sync::Arc;
        PageResult {
            metadata: ObjectMetadata {
                content_type: None,
                version: page.version.clone(),
                length: 3,
                expires_at: ExpiresAt::from_system_time(std::time::UNIX_EPOCH).unwrap(),
            },
            plaintext: VerifiedPage {
                inner: Arc::new(VerifiedBytes {
                    page: page.clone(),
                    storage: crate::memory::fixture_plaintext(&flights.admission, None, &[1, 2, 3]),
                }),
            },
            ciphertext: CiphertextPage {
                pinned: true,
                provenance: None,
                inner: Arc::new(CiphertextBytes {
                    pins: Default::default(),
                    envelope: PageEnvelope {
                        page_size: racer_wire::object::PageSize::DEFAULT,
                        cipher: crate::model::PageCipher::Xaes256Gcm,
                        page,
                        key_id: crate::model::key_id_from_generation(1, 1).unwrap(),
                        nonce: Nonce([0; 24]),
                        plaintext_length: 3,
                        ciphertext_length: 19,
                    },
                    storage: crate::memory::fixture_ciphertext_storage(
                        &flights.admission,
                        None,
                        &[0; 19],
                    ),
                }),
            },
        }
    }

    /// Every caller of a page shares one flight and its original bundle; finishing removes the
    /// entry before waiters are notified, so a later caller starts a new flight.
    #[test]
    fn concurrent_callers_share_one_flight_and_its_bundle() {
        let env = racer_io::Env::host();
        let flights = flights(&env);
        let scope = scope(&env);
        let (mut leader, mut first) = start(&flights, test_page(), &scope);
        let mut second = follow(&flights, test_page(), &scope);
        let mut copy = flights.join_copy(&test_page(), &scope).unwrap().unwrap();
        leader.retain(metric_lease()).unwrap();
        assert_eq!(flights.admission.used(ResourceClass::Flight), 1);
        assert_eq!(flights.admission.used(ResourceClass::Waiter), 3);
        assert_eq!(flights.admission.used(ResourceClass::ControlProgress), 1);
        assert!(wait(&mut first).is_pending());
        assert!(wait(&mut second).is_pending());
        let page = result(&flights, test_page());
        leader.publish(page.clone().into()).unwrap();
        assert!(!flights.acquiring(&test_page()));
        assert_eq!(flights.admission.used(ResourceClass::Flight), 0);
        assert_eq!(flights.admission.used(ResourceClass::ControlProgress), 0);
        for waiter in [&mut first, &mut second, &mut copy] {
            let Poll::Ready(Ok(AcquiredPage::Plaintext(shared))) = wait(waiter) else {
                panic!("shared publication");
            };
            assert!(std::sync::Arc::ptr_eq(
                &shared.plaintext.inner,
                &page.plaintext.inner
            ));
            assert!(std::sync::Arc::ptr_eq(
                &shared.ciphertext.inner,
                &page.ciphertext.inner
            ));
        }
        drop(start(&flights, test_page(), &scope));
        drop((first, second, copy));
        assert_eq!(flights.admission.used(ResourceClass::Waiter), 0);
    }

    /// A rejected or canceled leader fails its flight for everyone, and each waiter may retry
    /// with its own rights; other failures are about the page and are final.
    #[test]
    fn leader_failures_reach_waiters_who_may_retry() {
        let env = racer_io::Env::host();
        let flights = flights(&env);
        let scope = scope(&env);
        for (error, retry) in [
            (Error::OriginRejected, true),
            (Error::OriginForbidden, true),
            (Error::Canceled, true),
            (Error::DeadlineExceeded, true),
            (Error::Unauthorized, false),
            (Error::NotFound, false),
            (Error::Io, false),
        ] {
            let (leader, mut first) = start(&flights, test_page(), &scope);
            let mut second = follow(&flights, test_page(), &scope);
            leader.fail(error);
            assert!(matches!(wait(&mut first), Poll::Ready(Err(e)) if e == error));
            assert!(matches!(wait(&mut second), Poll::Ready(Err(e)) if e == error));
            assert_eq!(leader_failure(error), retry, "{error:?}");
            // The retrying waiter starts its own flight.
            drop(start(&flights, test_page(), &scope));
        }
    }

    /// Dropping the leader without an outcome fails the flight `Canceled`, a leader failure.
    #[test]
    fn dropped_leader_fails_its_waiters_canceled() {
        let env = racer_io::Env::host();
        let flights = flights(&env);
        let scope = scope(&env);
        let (leader, mut waiter) = start(&flights, test_page(), &scope);
        drop(leader);
        assert!(matches!(
            wait(&mut waiter),
            Poll::Ready(Err(Error::Canceled))
        ));
        assert!(!flights.acquiring(&test_page()));
        assert_eq!(flights.admission.used(ResourceClass::Flight), 0);
    }

    /// A publication for another page is rejected and fails the flight.
    #[test]
    fn invalid_publication_fails_the_flight() {
        let env = racer_io::Env::host();
        let flights = flights(&env);
        let scope = scope(&env);
        let (leader, mut waiter) = start(&flights, test_page(), &scope);
        let mut bad = result(&flights, test_page());
        bad.metadata.length = 4;
        assert_eq!(leader.publish(bad.into()), Err(Error::CorruptRecord));
        assert!(matches!(
            wait(&mut waiter),
            Poll::Ready(Err(Error::CorruptRecord))
        ));
    }

    /// A flight admits `waiters_per_flight` waiters; another join, copy or not, fails `FlightFull`
    /// until one detaches.
    #[test]
    fn waiter_cap_is_flight_full() {
        let env = racer_io::Env::host();
        let flights = flights_with(
            &env,
            8,
            FlightLimits {
                waiters_per_flight: 2,
            },
        );
        let failures = crate::telemetry::Failures::default();
        flights
            .admission
            .policy()
            .set_observer(failures.observer(crate::model::WorkerId(0)));
        let scope = scope(&env);
        let (leader, first) = start(&flights, test_page(), &scope);
        let second = follow(&flights, test_page(), &scope);
        assert!(matches!(
            flights.join(test_page(), &origin(), &scope, &budget()),
            Err(Error::FlightFull)
        ));
        assert!(matches!(
            flights.join_copy(&test_page(), &scope),
            Err(Error::FlightFull)
        ));
        let mut text = String::new();
        failures.write_gate_events(&mut text).unwrap();
        assert!(text.contains("gate=WaiterCap"), "{text}");
        drop(second);
        drop(follow(&flights, test_page(), &scope));
        drop((leader, first));
        assert_eq!(flights.admission.used(ResourceClass::Waiter), 0);
    }

    /// A copy join never starts a flight.
    #[test]
    fn copy_join_never_starts_a_flight() {
        let env = racer_io::Env::host();
        let flights = flights(&env);
        let scope = scope(&env);
        assert!(flights.join_copy(&test_page(), &scope).unwrap().is_none());
        assert!(!flights.acquiring(&test_page()));
        let (leader, _waiter) = start(&flights, test_page(), &scope);
        assert!(flights.acquiring(&test_page()));
        assert!(flights.join_copy(&test_page(), &scope).unwrap().is_some());
        drop(leader);
    }

    /// A new flight needs a budget that can act; joining a running one does not.
    #[test]
    fn starting_needs_a_live_budget_but_joining_does_not() {
        let env = racer_io::Env::host();
        let flights = flights(&env);
        let scope = scope(&env);
        let expired = AcquisitionBudget::new(env.ctx.clock.now(), 3);
        let exhausted = AcquisitionBudget::new(scope.deadline.0, 0);
        assert!(matches!(
            flights.join(test_page(), &origin(), &scope, &expired),
            Err(Error::DeadlineExceeded)
        ));
        assert!(matches!(
            flights.join(test_page(), &origin(), &scope, &exhausted),
            Err(Error::Unavailable)
        ));
        let (leader, _waiter) = start(&flights, test_page(), &scope);
        assert!(matches!(
            flights.join(test_page(), &origin(), &scope, &exhausted),
            Ok(Joined::Waiter(_))
        ));
        drop(leader);
    }

    /// The driver learns once the last waiter detached; the entry stays until it finishes.
    #[test]
    fn last_waiter_gone_wakes_the_driver_and_keeps_the_entry() {
        let env = racer_io::Env::host();
        let flights = flights(&env);
        let (scope_a, scope_b) = (scope(&env), scope(&env));
        let (leader, a) = start(&flights, test_page(), &scope_a);
        let b = follow(&flights, test_page(), &scope_b);
        let count = std::sync::Arc::new(crate::test_support::WakeCounter::default());
        let waker = Waker::from(count.clone());
        let mut cx = Context::from_waker(&waker);
        assert!(!leader.poll_unwanted(&mut cx));
        drop(a);
        assert_eq!(count.count(), 0);
        assert!(!leader.poll_unwanted(&mut cx));
        drop(b);
        assert_eq!(count.count(), 1);
        assert!(leader.poll_unwanted(&mut cx));
        assert!(flights.acquiring(&test_page()));
        assert!(matches!(
            flights.join(test_page(), &origin(), &scope_a, &budget()),
            Ok(Joined::Waiter(_))
        ));
        drop(leader);
        assert!(!flights.acquiring(&test_page()));
    }

    /// A waiter's own cancellation or deadline ends only its wait, woken without I/O.
    #[test]
    fn waiter_scope_ends_only_its_own_wait() {
        let clock = racer_io::SimClock::new(744);
        let env = racer_io::Env::new(racer_io::Driver::Uring, clock.ctx(0));
        let flights = flights(&env);
        let long = scope(&env);
        let short = RequestScope::on(
            &env.ctx.clock,
            crate::model::RequestId([1; 16]),
            env.ctx.clock.now() + Duration::from_millis(50),
        )
        .unwrap();
        let canceled = scope(&env);
        let (leader, mut first) = start(&flights, test_page(), &long);
        let mut expiring = follow(&flights, test_page(), &short);
        let mut leaving = follow(&flights, test_page(), &canceled);
        let count = std::sync::Arc::new(crate::test_support::WakeCounter::default());
        let waker = Waker::from(count.clone());
        let mut cx = Context::from_waker(&waker);
        let mut waiting = Box::pin(expiring.wait());
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        assert!(flights.timers().timers() > 0);
        clock.advance(Duration::from_millis(60));
        flights.poll_with_context(&mut cx, 8).unwrap();
        flights.timers().poll_budgeted(8).unwrap();
        assert!(count.count() > 0);
        assert!(matches!(
            waiting.as_mut().poll(&mut cx),
            Poll::Ready(Err(Error::DeadlineExceeded))
        ));
        drop(waiting);
        canceled.cancel().unwrap();
        assert!(matches!(
            wait(&mut leaving),
            Poll::Ready(Err(Error::Canceled))
        ));
        assert!(wait(&mut first).is_pending());
        leader
            .publish(result(&flights, test_page()).into())
            .unwrap();
        assert!(matches!(wait(&mut first), Poll::Ready(Ok(_))));
        // A waiter that settled its own scope can still observe the shared result.
        assert!(matches!(
            poll(std::pin::pin!(expiring.settled())),
            Poll::Ready(Ok(_))
        ));
    }

    /// Shutdown stops joins, tells drivers to stop, and waits for them to finish.
    #[test]
    fn drain_stops_joins_and_waits_for_running_drivers() {
        let env = racer_io::Env::host();
        let flights = flights(&env);
        let scope = scope(&env);
        let (leader, mut waiter) = start(&flights, test_page(), &scope);
        let count = std::sync::Arc::new(crate::test_support::WakeCounter::default());
        let waker = Waker::from(count.clone());
        let mut cx = Context::from_waker(&waker);
        assert!(!leader.poll_unwanted(&mut cx));
        let mut drain = flights.drain(&scope);
        assert_eq!(count.count(), 1);
        assert!(leader.poll_unwanted(&mut cx));
        assert!(matches!(
            flights.join(page(1), &origin(), &scope, &budget()),
            Err(Error::Canceled)
        ));
        assert!(matches!(
            flights.join_copy(&test_page(), &scope),
            Err(Error::Canceled)
        ));
        assert!(drain.as_mut().poll(&mut cx).is_pending());
        leader.fail(Error::Canceled);
        assert!(matches!(
            wait(&mut waiter),
            Poll::Ready(Err(Error::Canceled))
        ));
        assert!(matches!(drain.as_mut().poll(&mut cx), Poll::Ready(Ok(()))));
    }

    /// The worker drives a detached driver after every caller is gone.
    #[test]
    fn worker_poll_drives_a_driver_after_its_callers_leave() {
        let env = racer_io::Env::host();
        let flights = flights(&env);
        let scope = scope(&env);
        let (leader, waiter) = start(&flights, test_page(), &scope);
        let (send, receive) = futures::channel::oneshot::channel::<()>();
        flights
            .drivers()
            .reserve()
            .unwrap()
            .submit_detached(Box::pin(async move {
                receive.await.map_err(|_| Error::Io)?;
                leader.fail(Error::Io);
                Ok::<_, Error>(())
            }));
        drop(waiter);
        flights.poll_budgeted(1).unwrap();
        assert_eq!(flights.len(), 1);
        send.send(()).unwrap();
        assert!(matches!(
            poll(flights.drain(&scope).as_mut()),
            Poll::Ready(Ok(()))
        ));
        assert_eq!(flights.len(), 0);
        assert_eq!(flights.drivers().pending(), 0);
    }

    /// Expiry sampling is bounded and reports each running driver's stage.
    #[test]
    fn expiry_snapshot_samples_running_flights() {
        let env = racer_io::Env::host();
        for count in [0, 6, 9] {
            let flights = flights(&env);
            let scope = scope(&env);
            let mut running: Vec<_> = (0..count)
                .map(|number| start(&flights, page(number), &scope))
                .collect();
            let held = flights.reserve_copy_flight(&page(99), &scope).unwrap();
            let now = env.ctx.clock.now();
            let facts = flights.expiry_snapshot_without_ticket(now);
            assert_eq!(facts.total, count as usize);
            assert_eq!(
                facts.entries.iter().flatten().count(),
                (count as usize).min(6)
            );
            assert_eq!(facts.flight_used, count as usize + 1);
            assert!(facts.entries.iter().flatten().all(|e| e.stage.is_none()));
            if let Some((leader, _)) = running.first_mut() {
                let diagnostic = leader.diagnostic();
                diagnostic.set(DriverStage::CandidateCompositeCall);
                let entry = flights.expiry_snapshot_without_ticket(now).entries[0].unwrap();
                assert_eq!(entry.stage, Some(DriverStage::CandidateCompositeCall));
                assert_eq!(entry.lifecycle, FlightState::Acquiring);
                assert_eq!(entry.waiters, 1);
            }
            drop((held, running));
            assert_eq!(flights.admission.used(ResourceClass::Flight), 0);
        }
    }

    /// Original scope expiry wins over the allowance and emits no expiry snapshot.
    #[test]
    fn expiry_snapshot_scope_deadline_is_excluded() {
        let clock = racer_io::SimClock::new(743);
        let env = racer_io::Env::new(racer_io::Driver::Uring, clock.ctx(0));
        let flights = flights_with(
            &env,
            1,
            FlightLimits {
                waiters_per_flight: 8,
            },
        );
        let failures = crate::telemetry::Failures::default();
        flights
            .admission
            .policy()
            .set_observer(failures.observer(crate::model::WorkerId(0)));
        let owner_scope = scope(&env);
        let short = RequestScope::on(
            &env.ctx.clock,
            crate::model::RequestId([3; 16]),
            env.ctx.clock.now() + Duration::from_millis(50),
        )
        .unwrap();
        let active = start(&flights, test_page(), &owner_scope);
        let context = origin();
        let next_budget = budget();
        let mut waiting = Box::pin(flights.join_wait(page(1), &context, &short, &next_budget));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        clock.advance(Duration::from_millis(101));
        assert!(matches!(
            waiting.as_mut().poll(&mut cx),
            Poll::Ready(Err(Error::DeadlineExceeded))
        ));
        let mut text = String::new();
        failures.write_flight_expiry(&mut text).unwrap();
        assert!(text.contains("total=0 retained=0"));
        text.clear();
        failures.write_gate_events(&mut text).unwrap();
        assert!(text.contains("reason=ScopeDeadline kind=Join events=1"));
        drop(active);
    }

    /// Queue fairness cannot mask original budget errors.
    #[test]
    fn bounded_admission_absent_budget_precedes_fifo() {
        let env = racer_io::Env::host();
        let flights = flights_with(
            &env,
            1,
            FlightLimits {
                waiters_per_flight: 8,
            },
        );
        let (context, scope) = (origin(), scope(&env));
        let active = start(&flights, test_page(), &scope);
        let queued_budget = budget();
        let mut queued = Box::pin(flights.join_wait(page(1), &context, &scope, &queued_budget));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(queued.as_mut().poll(&mut cx).is_pending());
        let expired = AcquisitionBudget::new(env.ctx.clock.now(), 0);
        assert!(matches!(
            flights.join(page(1), &context, &scope, &expired),
            Err(Error::DeadlineExceeded)
        ));
        let exhausted = AcquisitionBudget::new(scope.deadline.0, 0);
        assert!(matches!(
            flights.join(page(1), &context, &scope, &exhausted),
            Err(Error::Unavailable)
        ));
        assert!(matches!(
            flights.join(page(1), &context, &scope, &budget()),
            Err(Error::Overloaded)
        ));
        // Callers for a running page still join it.
        assert!(matches!(
            flights.join(test_page(), &context, &scope, &exhausted),
            Ok(Joined::Waiter(_))
        ));
        assert_eq!(flights.admission_state().0, 1);
        drop((queued, active));
        assert_eq!(flights.admission_state(), (0, 0, false));
    }

    /// Canceling the parked head notifies an already registered successor.
    #[test]
    fn bounded_admission_head_cancel_wakes_queued_successor() {
        let env = racer_io::Env::host();
        let flights = flights_with(
            &env,
            1,
            FlightLimits {
                waiters_per_flight: 8,
            },
        );
        let (context, scope, canceled) = (origin(), scope(&env), scope(&env));
        let (head_budget, tail_budget) = (budget(), budget());
        let active = start(&flights, test_page(), &scope);
        let mut head = Box::pin(flights.join_wait(page(1), &context, &canceled, &head_budget));
        let mut tail = Box::pin(flights.join_wait(page(2), &context, &scope, &tail_budget));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(head.as_mut().poll(&mut cx).is_pending());
        let count = std::sync::Arc::new(crate::test_support::WakeCounter::default());
        let wake = Waker::from(count.clone());
        let mut tail_cx = Context::from_waker(&wake);
        assert!(tail.as_mut().poll(&mut tail_cx).is_pending());
        let before = count.count();
        canceled.cancel().unwrap();
        assert!(matches!(
            head.as_mut().poll(&mut cx),
            Poll::Ready(Err(Error::Canceled))
        ));
        drop(head);
        assert!(count.count() > before);
        assert!(tail.as_mut().poll(&mut tail_cx).is_pending());
        let before = count.count();
        drop(active);
        assert!(
            count.count() > before,
            "successor retains capacity notification"
        );
        let Poll::Ready(Ok(Joined::Lead(leader, waiter))) = tail.as_mut().poll(&mut tail_cx) else {
            panic!("successor admission");
        };
        drop((tail, leader, waiter));
        assert_eq!(flights.admission_state(), (0, 0, false));
    }

    /// Real queue capacity rejects one caller and cancellation advances the head.
    #[test]
    fn bounded_admission_queue_overflow_and_head_cancel() {
        let env = racer_io::Env::host();
        let mut limits = crate::test_support::cluster::config(false).limits;
        limits.queue_entries = std::num::NonZeroUsize::new(1).unwrap();
        limits.flights = std::num::NonZeroUsize::new(1).unwrap();
        let flights = Rc::new(
            Flights::with_limits(
                Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(limits))),
                crate::test_support::availability(&env),
                FlightLimits {
                    waiters_per_flight: 8,
                },
                racer_io::Clock::host(),
                Rc::new(crate::drivers::DriverQueue::new(1024)),
                crate::test_support::timers(&env),
            )
            .unwrap(),
        );
        let failures = crate::telemetry::Failures::default();
        flights
            .admission
            .policy()
            .set_observer(failures.observer(crate::model::WorkerId(0)));
        let (context, scope, head_scope) = (origin(), scope(&env), scope(&env));
        let (head_budget, next_budget) = (budget(), budget());
        let active = start(&flights, test_page(), &scope);
        let mut head = Box::pin(flights.join_wait(page(1), &context, &head_scope, &head_budget));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(head.as_mut().poll(&mut cx).is_pending());
        let mut overflow = Box::pin(flights.join_wait(page(1), &context, &scope, &next_budget));
        assert!(matches!(
            overflow.as_mut().poll(&mut cx),
            Poll::Ready(Err(Error::Overloaded))
        ));
        drop(overflow);
        let mut output = String::new();
        failures.write_gate_events(&mut output).unwrap();
        assert!(output.contains("reason=QueueFull kind=Join events=1"));
        head_scope.cancel().unwrap();
        assert!(matches!(
            head.as_mut().poll(&mut cx),
            Poll::Ready(Err(Error::Canceled))
        ));
        drop(head);
        let mut next = Box::pin(flights.join_wait(page(1), &context, &scope, &next_budget));
        assert!(next.as_mut().poll(&mut cx).is_pending());
        drop(active);
        let Poll::Ready(Ok(Joined::Lead(leader, waiter))) = next.as_mut().poll(&mut cx) else {
            panic!("successor after cancellation");
        };
        drop((next, leader, waiter));
        assert_eq!(flights.admission_state(), (0, 0, false));
    }

    /// Immediate success creates no admission ticket, deadline, or capacity wake.
    #[test]
    fn bounded_admission_fast_path_and_cancel_cleanup() {
        let env = racer_io::Env::host();
        let flights = flights_with(
            &env,
            1,
            FlightLimits {
                waiters_per_flight: 8,
            },
        );
        let (context, scope, canceled) = (origin(), scope(&env), scope(&env));
        let (first_budget, second_budget) = (budget(), budget());
        let mut first = Box::pin(flights.join_wait(test_page(), &context, &scope, &first_budget));
        let mut cx = Context::from_waker(Waker::noop());
        let Poll::Ready(Ok(Joined::Lead(leader, active))) = first.as_mut().poll(&mut cx) else {
            panic!("immediate admission");
        };
        assert_eq!(flights.admission_state(), (0, 0, false));
        let mut waiting = Box::pin(flights.join_wait(page(1), &context, &canceled, &second_budget));
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        assert_eq!(flights.admission_state(), (1, 1, true));
        canceled.cancel().unwrap();
        assert!(matches!(
            flights.join(page(1), &context, &canceled, &budget()),
            Err(Error::Canceled)
        ));
        assert!(matches!(
            waiting.as_mut().poll(&mut cx),
            Poll::Ready(Err(Error::Canceled))
        ));
        drop(waiting);
        assert_eq!(flights.admission_state(), (0, 0, false));
        drop((first, leader, active));
    }

    /// Shutdown cannot report drained while a queued caller still owns admission.
    #[test]
    fn bounded_admission_drain_waits_for_ticket_retirement() {
        let env = racer_io::Env::host();
        let flights = flights_with(
            &env,
            1,
            FlightLimits {
                waiters_per_flight: 8,
            },
        );
        let (context, scope) = (origin(), scope(&env));
        let next_budget = budget();
        let active = start(&flights, test_page(), &scope);
        let mut waiting = Box::pin(flights.join_wait(page(1), &context, &scope, &next_budget));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        drop(active);
        let mut drain = flights.drain(&scope);
        assert!(drain.as_mut().poll(&mut cx).is_pending());
        assert!(matches!(
            waiting.as_mut().poll(&mut cx),
            Poll::Ready(Err(Error::Canceled))
        ));
        drop(waiting);
        assert!(matches!(drain.as_mut().poll(&mut cx), Poll::Ready(Ok(()))));
        assert_eq!(flights.admission_state(), (0, 0, false));
    }

    /// Admission expiry is finite, wakes without I/O, and never renews the budget.
    #[test]
    fn bounded_admission_original_deadline_and_allowance_are_distinct() {
        for original_expires in [false, true] {
            let clock = racer_io::SimClock::new(741);
            let env = racer_io::Env::new(racer_io::Driver::Uring, clock.ctx(0));
            let now = env.ctx.clock.now();
            let flights = flights_with(
                &env,
                1,
                FlightLimits {
                    waiters_per_flight: 8,
                },
            );
            let failures = crate::telemetry::Failures::default();
            flights
                .admission
                .policy()
                .set_observer(failures.observer(crate::model::WorkerId(0)));
            let context = origin();
            let scope = RequestScope::on(
                &env.ctx.clock,
                crate::model::RequestId([0; 16]),
                now + Duration::from_secs(30),
            )
            .unwrap();
            let first = start(&flights, test_page(), &scope);
            let original = now
                + if original_expires {
                    Duration::from_millis(50)
                } else {
                    Duration::from_secs(30)
                };
            let budget = AcquisitionBudget::new(original, 3);
            let mut waiting = Box::pin(flights.join_wait(page(1), &context, &scope, &budget));
            let count = std::sync::Arc::new(crate::test_support::WakeCounter::default());
            let waker = Waker::from(count.clone());
            let mut cx = Context::from_waker(&waker);
            assert!(waiting.as_mut().poll(&mut cx).is_pending());
            clock.advance(Duration::from_millis(40));
            assert!(waiting.as_mut().poll(&mut cx).is_pending());
            if !original_expires {
                clock.advance(Duration::from_millis(59));
                assert!(waiting.as_mut().poll(&mut cx).is_pending());
            }
            let before = count.count();
            clock.advance(Duration::from_millis(if original_expires { 61 } else { 1 }));
            flights.poll_with_context(&mut cx, 8).unwrap();
            flights.timers().poll_budgeted(8).unwrap();
            assert!(count.count() > before);
            let expected = if original_expires {
                Error::DeadlineExceeded
            } else {
                Error::Overloaded
            };
            assert!(
                matches!(waiting.as_mut().poll(&mut cx), Poll::Ready(Err(error)) if error == expected)
            );
            drop(waiting);
            assert_eq!(budget.deadline(), original);
            assert_eq!(budget.remaining_attempts(), 3);
            let mut events = String::new();
            failures.write_gate_events(&mut events).unwrap();
            let reason = if original_expires {
                "BudgetDeadline"
            } else {
                "AllowanceExpired"
            };
            assert!(
                events.contains(&format!("reason={reason} kind=Join events=1")),
                "{events}"
            );
            assert!(events.contains("last_observed_cause=Some(FlightQuota) cause_time=prior_observation_not_terminal_capacity"), "{events}");
            let mut expiry = String::new();
            failures.write_flight_expiry(&mut expiry).unwrap();
            if original_expires {
                assert!(expiry.contains("total=0 retained=0"), "{expiry}");
            } else {
                assert!(expiry.contains("total=1 retained=1"), "{expiry}");
                assert!(
                    expiry.contains("total_entries=1 sampled=1 omitted=0 truncated=false"),
                    "{expiry}"
                );
                assert!(expiry.contains("overshoot_us=0"), "{expiry}");
                assert!(expiry.contains("caller_head=Some(true)"), "{expiry}");
                assert!(expiry.contains("caller_age_us=Some(100000)"), "{expiry}");
            }
            drop(first);
            assert_eq!(flights.admission.used(ResourceClass::Waiter), 0);
            assert_eq!(flights.admission.used(ResourceClass::Flight), 0);
        }
    }

    /// A queued follower joins its page without waiting behind a different page.
    #[test]
    fn bounded_admission_queued_same_page_bypasses_unrelated_head() {
        let env = racer_io::Env::host();
        let flights = flights_with(
            &env,
            1,
            FlightLimits {
                waiters_per_flight: 8,
            },
        );
        let (context, scope) = (origin(), scope(&env));
        let (first_budget, other_budget, same_budget) = (budget(), budget(), budget());
        let active = start(&flights, test_page(), &scope);
        let mut first = Box::pin(flights.join_wait(page(1), &context, &scope, &first_budget));
        let mut other = Box::pin(flights.join_wait(page(2), &context, &scope, &other_budget));
        let mut same = Box::pin(flights.join_wait(page(1), &context, &scope, &same_budget));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(first.as_mut().poll(&mut cx).is_pending());
        assert!(other.as_mut().poll(&mut cx).is_pending());
        assert!(same.as_mut().poll(&mut cx).is_pending());
        drop(active);
        let Poll::Ready(Ok(Joined::Lead(leader, one))) = first.as_mut().poll(&mut cx) else {
            panic!("FIFO head");
        };
        assert!(other.as_mut().poll(&mut cx).is_pending());
        let Poll::Ready(Ok(Joined::Waiter(two))) = same.as_mut().poll(&mut cx) else {
            panic!("same page must coalesce");
        };
        assert_eq!(flights.admission.used(ResourceClass::Flight), 1);
        assert_eq!(flights.len(), 1);
        drop((first, same, other, leader, one, two));
        assert_eq!(flights.admission_state(), (0, 0, false));
    }

    /// A queued caller is admitted once the running flight finishes, not when its callers leave.
    #[test]
    fn bounded_admission_waits_for_the_running_flight_to_finish() {
        let env = racer_io::Env::host();
        let flights = flights_with(
            &env,
            1,
            FlightLimits {
                waiters_per_flight: 8,
            },
        );
        let (context, scope) = (origin(), scope(&env));
        let next_budget = budget();
        let (leader, first) = start(&flights, test_page(), &scope);
        let count = std::sync::Arc::new(crate::test_support::WakeCounter::default());
        let waker = Waker::from(count.clone());
        let mut cx = Context::from_waker(&waker);
        let mut waiting = Box::pin(flights.join_wait(page(1), &context, &scope, &next_budget));
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        assert_eq!(flights.admission.used(ResourceClass::Waiter), 2);
        drop(first);
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        assert_eq!(flights.admission.used(ResourceClass::Flight), 1);
        let before = count.count();
        leader.fail(Error::Canceled);
        assert!(count.count() > before);
        let Poll::Ready(Ok(Joined::Lead(next, waiter))) = waiting.as_mut().poll(&mut cx) else {
            panic!("completion must admit the queued page");
        };
        assert_eq!(flights.admission.used(ResourceClass::Waiter), 1);
        drop((waiting, next, waiter));
        assert_eq!(flights.admission.used(ResourceClass::Waiter), 0);
        assert_eq!(flights.admission.used(ResourceClass::Flight), 0);
    }

    /// New reads cannot barge, but callers for a running page still coalesce.
    #[test]
    fn bounded_admission_fifo_drop_and_existing_page_bypass() {
        let env = racer_io::Env::host();
        let flights = flights_with(
            &env,
            1,
            FlightLimits {
                waiters_per_flight: 8,
            },
        );
        let (context, scope) = (origin(), scope(&env));
        let (head_budget, tail_budget) = (budget(), budget());
        let active = start(&flights, test_page(), &scope);
        let mut head = Box::pin(flights.join_wait(page(1), &context, &scope, &head_budget));
        let mut tail = Box::pin(flights.join_wait(page(2), &context, &scope, &tail_budget));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(head.as_mut().poll(&mut cx).is_pending());
        assert!(tail.as_mut().poll(&mut cx).is_pending());
        let joined = follow(&flights, test_page(), &scope);
        drop((joined, active));
        assert!(tail.as_mut().poll(&mut cx).is_pending());
        assert!(matches!(
            flights.join(page(2), &context, &scope, &budget()),
            Err(Error::Overloaded)
        ));
        drop(head);
        let Poll::Ready(Ok(Joined::Lead(leader, next))) = tail.as_mut().poll(&mut cx) else {
            panic!("dropping the head must admit its successor");
        };
        drop((tail, leader, next));
        assert_eq!(flights.admission.used(ResourceClass::Waiter), 0);
        assert_eq!(flights.admission.used(ResourceClass::Flight), 0);
    }

    #[test]
    fn partition_transfer_and_reunite_conserve_attempts() {
        let deadline = Instant::now() + std::time::Duration::from_secs(60);
        let mut original = AcquisitionBudget::new(deadline, 16);
        original
            .begin_peer_attempt(Instant::now(), deadline)
            .unwrap();
        let mut child = original.partition(5).unwrap();
        child.begin_peer_attempt(Instant::now(), deadline).unwrap();
        original.reunite(child).unwrap();
        assert_eq!(original.remaining_attempts(), 14);
        assert_eq!(original.deadline(), deadline);
        let moved = original.transfer();
        assert_eq!(moved.remaining_attempts(), 14);
        assert_eq!(original.remaining_attempts(), 0);
    }

    #[test]
    fn partition_transfer_and_peer_debits_conserve_original_credits() {
        let mut original = budget();
        let deadline = original.deadline();
        assert!(matches!(
            original.partition(4),
            Err(racer_core::read::Error::Unavailable)
        ));
        assert_eq!(original.remaining_attempts(), 3);
        let mut child = original.partition(2).unwrap();
        assert_eq!(original.remaining_attempts(), 1);
        assert_eq!(
            child.begin_peer_attempt(Instant::now(), deadline),
            Ok(deadline)
        );
        let transferred = child.transfer();
        assert_eq!(child.remaining_attempts(), 0);
        assert_eq!(transferred.remaining_attempts(), 1);
        assert_eq!(transferred.deadline(), deadline);
    }

    #[test]
    fn request_context_must_match_both_cache_and_key_before_join() {
        let page = test_page();
        let mut context = OriginContext {
            object: page.version.object.clone(),
            metadata: None,
            authorization: None,
        };
        assert_eq!(validate_context(&page, &context), Ok(()));
        context.object.key = CacheKey([1; 32]);
        assert_eq!(
            validate_context(&page, &context),
            Err(Error::InvalidRequest)
        );
        context.object = page.version.object.clone();
        context.object.cache = CacheId("other".into());
        assert_eq!(
            validate_context(&page, &context),
            Err(Error::InvalidRequest)
        );
    }

    #[test]
    fn retry_debits_original_attempts_without_extending_deadline() {
        let now = Instant::now();
        let original = now + Duration::from_secs(5);
        let later = original + Duration::from_secs(10);
        let mut budget = AcquisitionBudget::new(original, 2);
        assert_eq!(budget.begin_attempt(now, later), Ok(original));
        assert_eq!(budget.begin_attempt(now, later), Ok(original));
        assert_eq!(
            budget.begin_attempt(now, later),
            Err(racer_core::read::Error::Unavailable)
        );
        assert_eq!(budget.deadline(), original);
    }

    #[test]
    fn remaining_callers_keep_independent_budgets_and_inclusive_deadlines() {
        let now = Instant::now();
        let deadline = now + Duration::from_secs(5);
        let mut first = AcquisitionBudget::new(deadline, 1);
        let mut remaining = AcquisitionBudget::new(deadline, 1);
        assert_eq!(first.begin_attempt(now, deadline), Ok(deadline));
        assert_eq!(
            first.begin_attempt(now, deadline),
            Err(racer_core::read::Error::Unavailable)
        );
        assert_eq!(
            remaining.begin_attempt(now, now),
            Err(racer_core::read::Error::DeadlineExceeded)
        );
        // Expiry checks do not consume unrelated credits.
        assert_eq!(
            first.begin_attempt(deadline, deadline),
            Err(racer_core::read::Error::DeadlineExceeded)
        );
    }
}

mod timeouts {
    use crate::error::Error;
    use crate::error::Operation;
    use crate::error::Result;
    use crate::model::ExpiresAt;
    use crate::model::MetadataSelector;
    use crate::model::ObjectMetadata;
    use crate::model::ObjectVersion;
    use crate::model::PageNumber;
    use crate::model::RequestId;
    use crate::model::StrongEtag;
    use crate::peer::Requester;
    use crate::peer::forwarding::Forwarding;
    use crate::peer::forwarding::VerifiedResponse;
    use crate::peer::protocol::FetchMode;
    use crate::peer::protocol::Operation as PeerOperation;
    use crate::peer::protocol::PeerRequest;
    use crate::peer::protocol::PeerResponse;
    use crate::peer::protocol::Signatures;
    use crate::read::candidates::*;
    use crate::read::flight::AcquisitionBudget;
    use crate::runtime::RequestScope;
    use crate::security::OriginContext;
    use crate::test_support::security::network;
    use crate::topology::Candidates;
    use crate::topology::Member;
    use crate::topology::Membership;
    use racer_wire::control::MembershipVersion;
    use racer_wire::control::NodeId;
    use std::cell::Cell;
    use std::cell::RefCell;
    use std::future::Future;
    use std::future::poll_fn;
    use std::pin::Pin;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::task::Context;
    use std::task::Poll;
    use std::time::Duration;
    use std::time::Instant;

    struct Call {
        scope: RequestScope,
        signed_deadline: Instant,
        destination: NodeId,
        copy: bool,
        attempts: u32,
    }

    struct Peers {
        /// The requesting node.
        local: NodeId,
        calls: RefCell<Vec<Call>>,
        signers: Vec<Rc<Signatures>>,
        stalled: usize,
        fenced: Cell<bool>,
        late_success: bool,
        /// Page requests fail at once with a transport error (`Io`).
        fail_pages: Cell<bool>,
        /// The destination answers page requests with a signed
        /// `Unavailable`, as a rank 0 whose origin fetch failed does.
        pages_unavailable: Cell<bool>,
        /// The next this many page requests are shed by their destination
        /// (a signed `Overloaded`, as a hot page's owner does).
        shed_pages: Cell<usize>,
    }

    impl Peers {
        fn reply(&self, request: PeerRequest) -> Result<VerifiedResponse> {
            let sender = Forwarding::new(
                self.signers
                    .iter()
                    .find(|s| s.node() == &self.local)
                    .unwrap()
                    .clone(),
            );
            let receiver = Forwarding::new(
                self.signers
                    .iter()
                    .find(|s| s.node() == &request.route.destination)
                    .unwrap()
                    .clone(),
            );
            let metadata = ObjectMetadata {
                content_type: None,
                version: ObjectVersion {
                    object: request.origin.object.clone(),
                    etag: StrongEtag::test_value("fallback"),
                },
                length: 17,
                expires_at: ExpiresAt::test_time(
                    std::time::SystemTime::now() + Duration::from_secs(60),
                ),
            };
            let response = match &request.operation {
                PeerOperation::Page { .. } if self.pages_unavailable.get() => {
                    PeerResponse::Unavailable
                }
                PeerOperation::Page { .. } if self.shed_pages.get() > 0 => {
                    self.shed_pages.set(self.shed_pages.get() - 1);
                    PeerResponse::Overloaded
                }
                PeerOperation::Page { .. } => PeerResponse::Miss,
                _ => PeerResponse::Metadata(metadata),
            };
            let (signed, binding) = sender.sign_request(request)?;
            let admitted = receiver.verify_request(signed)?;
            let signed = receiver.sign_response(admitted.binding(), response)?;
            sender.verify_response(signed, &binding)
        }
    }

    impl Peers {
        fn request<'a>(
            &'a self,
            request: PeerRequest,
            membership: std::sync::Arc<crate::topology::Membership>,
            scope: &'a RequestScope,
        ) -> Operation<'a, VerifiedResponse> {
            assert!(scope.deadline.0 <= request.route.deadline.0);
            assert_eq!(request.route.deadline.0, request.origin.scope().deadline.0);
            assert_eq!(scope.request, request.route.request);
            let (original, share) = scope.body_deadlines.expect("local diagnostic deadlines");
            assert_eq!(original, scope.deadline.0);
            assert!(original >= share);
            let copy = match &request.operation {
                PeerOperation::Metadata { mode, .. } | PeerOperation::Page { mode, .. } => {
                    matches!(mode, FetchMode::CopyOnly)
                }
                PeerOperation::Prefetch { .. } => false,
            };
            let stalled = self.calls.borrow().len() < self.stalled;
            self.calls.borrow_mut().push(Call {
                scope: scope.clone(),
                signed_deadline: request.route.deadline.0,
                destination: request.route.destination.clone(),
                copy,
                attempts: request.route.remaining_attempts,
            });
            let refused =
                self.fail_pages.get() && matches!(&request.operation, PeerOperation::Page { .. });
            Box::pin(async move {
                let _membership = membership;
                if refused {
                    return Err(Error::Io);
                }
                if stalled {
                    // A successful result computed before timeout is still inadmissible
                    // if its transport completion fence arrives after the attempt ends.
                    let result = if self.late_success {
                        self.reply(request)
                    } else {
                        Err(Error::Canceled)
                    };
                    poll_fn(|_| {
                        if scope.cancellation.is_canceled() && self.fenced.get() {
                            Poll::Ready(())
                        } else {
                            Poll::Pending
                        }
                    })
                    .await;
                    result
                } else {
                    self.reply(request)
                }
            })
        }
    }

    struct Fixture {
        policy: CandidatePolicy,
        peers: Rc<Peers>,
        candidates: Candidates,
        context: OriginContext,
        scope: RequestScope,
        budget: AcquisitionBudget,
    }

    impl Fixture {
        fn bounded(mut self, env: &racer_io::Env, request: u8, seconds: u64, _links: u8) -> Self {
            let deadline = env.ctx.now() + Duration::from_secs(seconds);
            self.scope =
                RequestScope::on(&env.ctx.clock, RequestId([request; 16]), deadline).unwrap();
            self.budget = AcquisitionBudget::new(deadline, 16);
            self
        }
        fn new(
            env: &racer_io::Env,
            rank: Option<usize>,
            stalled: usize,
            late_success: bool,
        ) -> Self {
            let (_, placement, context, _, credentials) =
                crate::read::candidates::tests::fixture(env);
            let signers = network(env, 5);
            let membership = std::sync::Arc::new(
                Membership::validate(
                    MembershipVersion(1),
                    signers[..4]
                        .iter()
                        .enumerate()
                        .map(|(i, signer)| Member {
                            node: signer.node().clone(),
                            shares: std::num::NonZeroU32::new(4).unwrap(),
                            peer_endpoint: format!("127.0.0.1:{}", 8000 + i),
                            rails: vec![],
                            site: String::new(),
                        })
                        .collect(),
                )
                .unwrap(),
            );
            let candidates = placement.rank(membership, &context.object, PageNumber(0));
            let local = rank.map_or_else(
                || signers[4].node().clone(),
                |r| candidates.ordered[r].clone(),
            );
            let peers = Rc::new(Peers {
                local: local.clone(),
                calls: RefCell::new(vec![]),
                signers,
                stalled,
                fenced: Cell::new(true),
                late_success,
                fail_pages: Cell::new(false),
                pages_unavailable: Cell::new(false),
                shed_pages: Cell::new(0),
            });
            let policy = CandidatePolicy::new(
                local,
                placement,
                Requester::scripted(env.ctx.clock.clone(), peers.clone(), Peers::request),
                credentials,
                Arc::new(crate::control::cell::PublicationCell::new(
                    crate::control::Snapshot::retention(2),
                )),
                env.ctx.clone(),
                std::rc::Rc::new(crate::drivers::DriverQueue::new(1024)),
            );
            let scope = RequestScope::on(
                &env.ctx.clock,
                RequestId([3; 16]),
                Instant::now() + Duration::from_secs(1),
            )
            .unwrap();
            let budget = AcquisitionBudget::new(scope.deadline.0, 16);
            Self {
                policy,
                peers,
                candidates,
                context,
                scope,
                budget,
            }
        }

        fn page(&self) -> crate::model::PageId {
            crate::model::PageId {
                version: ObjectVersion {
                    object: self.context.object.clone(),
                    etag: StrongEtag::test_value("v"),
                },
                number: PageNumber(0),
            }
        }

        /// Resolve an `Acquire` of page 0; with `stall`, poll once and let `clock` pass the
        /// attempt timeout first.
        fn resolve_page(
            &mut self,
            clock: &racer_io::SimClock,
            stall: bool,
        ) -> Result<CandidateResolution> {
            let operation = PeerOperation::Page {
                page: self.page(),
                mode: FetchMode::Acquire,
            };
            let candidates = Candidates {
                membership: self.candidates.membership.clone(),
                ordered: self.candidates.ordered.clone(),
            };
            let mut resolve = self.policy.resolve_with_budget(
                candidates,
                &self.context,
                operation,
                &self.scope,
                &mut self.budget,
            );
            if stall {
                assert!(poll(resolve.as_mut()).is_pending());
                clock.advance(Duration::from_secs(2));
            }
            let Poll::Ready(result) = poll(resolve.as_mut()) else {
                panic!("bounded resolution")
            };
            result
        }

        /// Destinations of the calls from the `from`th on.
        fn visited(&self, from: usize) -> Vec<NodeId> {
            self.peers.calls.borrow()[from..]
                .iter()
                .map(|c| c.destination.clone())
                .collect()
        }

        fn operation(&self) -> PeerOperation {
            PeerOperation::Metadata {
                object: self.context.object.clone(),
                selector: MetadataSelector::Fresh,
                mode: FetchMode::Acquire,
            }
        }
    }

    fn poll<T>(future: Pin<&mut (impl Future<Output = T> + ?Sized)>) -> Poll<T> {
        future.poll(&mut Context::from_waker(futures::task::noop_waker_ref()))
    }

    fn expire(deadline: Instant) {
        std::thread::sleep(
            deadline.saturating_duration_since(Instant::now()) + Duration::from_millis(1),
        );
    }

    #[test]
    fn continuously_slow_candidate_reserves_fenced_fallback_and_conserves_credits() {
        let clock = racer_io::SimClock::new_at(94, Instant::now(), std::time::SystemTime::now());
        let sim_env = clock.ctx(0);
        let env = racer_io::Env::new(racer_io::Driver::Uring, sim_env.clone());
        let sim_ctx = sim_env.clone();
        let mut f = Fixture::new(&env, None, 1, true).bounded(&env, 94, 30, 24);
        let original = f.scope.deadline.0;
        f.peers.fenced.set(false);
        let operation = f.operation();
        let mut resolve = Box::pin(f.policy.resolve_with_budget(
            f.candidates,
            &f.context,
            operation,
            &f.scope,
            &mut f.budget,
        ));
        assert!(poll(resolve.as_mut()).is_pending());
        let first = f.peers.calls.borrow()[0].scope.clone();
        first.candidate_body_progress(1, 1000).unwrap();
        for received in 2..=10 {
            clock.advance(Duration::from_secs(1));
            first.candidate_body_progress(received, 1000).unwrap();
            assert!(poll(resolve.as_mut()).is_pending());
        }
        clock.advance(Duration::from_secs(1));
        assert_eq!(
            first.candidate_body_progress(11, 1000),
            Err(Error::DeadlineExceeded)
        );
        assert!(poll(resolve.as_mut()).is_pending());
        assert!(first.cancellation.is_canceled());
        assert_eq!(
            f.peers.calls.borrow().len(),
            1,
            "accepted I/O must fence first"
        );
        assert_eq!(f.scope.check(), Ok(()));
        f.peers.fenced.set(true);
        assert!(matches!(
            poll(resolve.as_mut()),
            Poll::Ready(Ok(CandidateResolution::Copy(_)))
        ));
        drop(resolve);
        let calls = f.peers.calls.borrow();
        assert_eq!(calls.len(), 2);
        assert!(calls.iter().all(|call| call.signed_deadline == original));
        assert_eq!(
            calls.iter().map(|call| call.attempts + 1).sum::<u32>() + f.budget.remaining_attempts(),
            16
        );
        assert_eq!(f.budget.deadline(), original);
        assert!(sim_ctx.clock.now() < original);
    }

    #[test]
    fn slow_body_without_alternative_or_failure_route_credit_keeps_original_ceiling() {
        for (opportunities, links) in [(1, 24), (3, 4)] {
            let clock =
                racer_io::SimClock::new_at(95, Instant::now(), std::time::SystemTime::now());
            let env = racer_io::Env::new(racer_io::Driver::Uring, clock.ctx(0));
            let mut f = Fixture::new(&env, None, 1, false).bounded(&env, 95, 30, links);
            let original = f.scope.deadline.0;
            f.peers.fenced.set(false);
            let operation = f.operation();
            let mut request = Box::pin(f.policy.request(
                &f.candidates.membership,
                &f.candidates.ordered[0],
                &f.context,
                &operation,
                FetchMode::Acquire,
                &f.scope,
                &mut f.budget,
                opportunities,
            ));
            assert!(poll(request.as_mut()).is_pending());
            let first = f.peers.calls.borrow()[0].scope.clone();
            first.candidate_body_progress(1, 1000).unwrap();
            for received in 2..=5 {
                clock.advance(Duration::from_secs(2));
                first.candidate_body_progress(received, 1000).unwrap();
                assert!(poll(request.as_mut()).is_pending());
            }
            // The original signed ceiling is retained, but known-body ETA now bounds
            // a trickle even without another affordable route. Expiry still fences.
            clock.advance(Duration::from_secs(2));
            assert_eq!(
                first.candidate_body_progress(6, 1000),
                Err(Error::DeadlineExceeded)
            );
            assert!(poll(request.as_mut()).is_pending());
            assert!(first.cancellation.is_canceled());
            assert_eq!(first.deadline.0, original);
            assert_eq!(f.scope.check(), Ok(()));
            assert_eq!(f.peers.calls.borrow()[0].signed_deadline, original);
            f.peers.fenced.set(true);
            assert!(matches!(
                poll(request.as_mut()),
                Poll::Ready(Err(Error::Unavailable))
            ));
            drop(request);
            assert_eq!(f.peers.calls.borrow().len(), 1);
            assert_eq!(
                f.peers.calls.borrow()[0].attempts + 1 + f.budget.remaining_attempts(),
                16
            );
        }
    }

    #[test]
    fn known_healthy_body_outlives_share_with_or_without_affordable_fallback() {
        for links in [4, 24] {
            let clock =
                racer_io::SimClock::new_at(100, Instant::now(), std::time::SystemTime::now());
            let sim_env = clock.ctx(0);
            let env = racer_io::Env::new(racer_io::Driver::Uring, sim_env.clone());
            let sim_ctx = sim_env.clone();
            let mut f = Fixture::new(&env, None, 1, false).bounded(&env, 100, 30, links);
            let original = f.scope.deadline.0;
            let operation = f.operation();
            let mut request = Box::pin(f.policy.request(
                &f.candidates.membership,
                &f.candidates.ordered[0],
                &f.context,
                &operation,
                FetchMode::Acquire,
                &f.scope,
                &mut f.budget,
                3,
            ));
            assert!(poll(request.as_mut()).is_pending());
            let first = f.peers.calls.borrow()[0].scope.clone();
            first.candidate_body_progress(10, 80).unwrap();
            for received in (20..=80).step_by(10) {
                clock.advance(Duration::from_secs(2));
                first.candidate_body_progress(received, 80).unwrap();
                assert!(poll(request.as_mut()).is_pending());
                assert!(!first.cancellation.is_canceled());
            }
            assert!(sim_ctx.clock.now() > first.body_deadlines.unwrap().1);
            assert_eq!(f.peers.calls.borrow()[0].signed_deadline, original);
            f.scope.cancel().unwrap();
            assert!(matches!(
                poll(request.as_mut()),
                Poll::Ready(Err(Error::Canceled))
            ));
            drop(request);
            assert_eq!(f.peers.calls.borrow().len(), 1);
        }
    }

    #[test]
    fn configured_total_cap_never_renews_or_accepts_late_success() {
        let clock = racer_io::SimClock::new_at(96, Instant::now(), std::time::SystemTime::now());
        let env = racer_io::Env::new(racer_io::Driver::Uring, clock.ctx(0));
        let mut f = Fixture::new(&env, None, 1, true).bounded(&env, 96, 60, 24);
        let original = f.scope.deadline.0;
        f.policy = f.policy.with_attempt_timeout(Duration::from_secs(6));
        f.peers.fenced.set(false);
        let operation = f.operation();
        let mut request = Box::pin(f.policy.request(
            &f.candidates.membership,
            &f.candidates.ordered[0],
            &f.context,
            &operation,
            FetchMode::Acquire,
            &f.scope,
            &mut f.budget,
            1,
        ));
        assert!(poll(request.as_mut()).is_pending());
        let first = f.peers.calls.borrow()[0].scope.clone();
        for _ in 0..5 {
            clock.advance(Duration::from_secs(1));
            // Checkout/head or unknown-length progress cannot renew the total cap.
            first.candidate_progress().unwrap();
            assert!(poll(request.as_mut()).is_pending());
        }
        clock.advance(Duration::from_secs(1));
        assert_eq!(first.candidate_progress(), Err(Error::DeadlineExceeded));
        assert!(poll(request.as_mut()).is_pending());
        assert!(first.cancellation.is_canceled());
        assert_eq!(f.scope.check(), Ok(()));
        assert_eq!(first.deadline.0, original);
        assert_eq!(f.peers.calls.borrow()[0].signed_deadline, original);
        f.peers.fenced.set(true);
        assert!(matches!(
            poll(request.as_mut()),
            Poll::Ready(Err(Error::Unavailable))
        ));
        drop(request);
        assert_eq!(f.peers.calls.borrow().len(), 1);
        assert_eq!(f.budget.remaining_attempts(), 0);
        assert_eq!(f.budget.deadline(), original);
    }

    #[test]
    fn candidate_final_early_credits_exhaustion_and_recovered_fallback() {
        for (credits, stalled, late, fails) in [(0, 0, false, true), (16, 1, true, false)] {
            let clock = racer_io::SimClock::new(198);
            let env = racer_io::Env::new(racer_io::Driver::Uring, clock.ctx(0));
            let mut f = Fixture::new(&env, None, stalled, late).bounded(&env, 198, 60, 24);
            f.budget = AcquisitionBudget::new(f.scope.deadline.0, credits);
            let failures = crate::telemetry::Failures::default();
            f.policy = f
                .policy
                .with_observer(failures.observer(crate::model::WorkerId(4)))
                .with_attempt_timeout(Duration::from_secs(1));
            let operation = f.operation();
            let mut resolve = f.policy.resolve_with_budget(
                f.candidates,
                &f.context,
                operation,
                &f.scope,
                &mut f.budget,
            );
            if stalled != 0 {
                assert!(poll(resolve.as_mut()).is_pending());
                clock.advance(Duration::from_secs(2));
            }
            let Poll::Ready(result) = poll(resolve.as_mut()) else {
                panic!("bounded resolution")
            };
            assert_eq!(result.is_err(), fails);
            drop(resolve);
            let mut text = String::new();
            failures.write_candidate_final(&mut text).unwrap();
            if fails {
                assert!(matches!(result, Err(Error::Unavailable)));
                assert!(text.contains("total=1 retained=1"), "{text}");
                assert!(text.contains("site=Exhausted"), "{text}");
                assert!(
                    text.contains("attempt=none site=Prepare raw=None effective=Some(Unavailable)"),
                    "{text}"
                );
                assert!(f.peers.calls.borrow().is_empty());
            } else {
                assert!(text.contains("total=0 retained=0"), "{text}");
                assert_eq!(f.peers.calls.borrow().len(), 2);
            }
            assert_eq!(f.scope.check(), Ok(()));
        }
    }

    #[test]
    fn candidate_final_preserves_late_success_and_effective_deadline_error() {
        let clock = racer_io::SimClock::new(199);
        let env = racer_io::Env::new(racer_io::Driver::Uring, clock.ctx(0));
        let mut f = Fixture::new(&env, None, 3, true).bounded(&env, 199, 60, 24);
        let failures = crate::telemetry::Failures::default();
        f.policy = f
            .policy
            .with_observer(failures.observer(crate::model::WorkerId(4)))
            .with_attempt_timeout(Duration::from_secs(1));
        let operation = f.operation();
        let mut resolve = f.policy.resolve_with_budget(
            f.candidates,
            &f.context,
            operation,
            &f.scope,
            &mut f.budget,
        );
        for _ in 0..3 {
            assert!(poll(resolve.as_mut()).is_pending());
            clock.advance(Duration::from_secs(2));
        }
        assert!(matches!(
            poll(resolve.as_mut()),
            Poll::Ready(Err(Error::Unavailable))
        ));
        drop(resolve);
        let mut text = String::new();
        failures.write_candidate_final(&mut text).unwrap();
        assert!(text.contains("total=1 retained=1"), "{text}");
        assert_eq!(
            text.matches(
                "raw=Some(Success) effective=Some(Unavailable) stop=Some(DeadlineExceeded)"
            )
            .count(),
            3,
            "{text}"
        );
        assert_eq!(f.budget.remaining_attempts(), 0);
        assert_eq!(f.scope.check(), Ok(()));
    }

    /// An owner above rank 0 whose page `Acquire` to rank 0
    /// is sent but unanswered within the attempt does not take origin
    /// authority (rank 0 is most likely still fetching); the walk ends
    /// `Unavailable` and the caller retries into rank 0's acquisition. A
    /// transport failure from rank 0 still lets the owner fetch.
    #[test]
    fn owner_page_walk_leaves_the_fetch_to_a_rank_zero_that_times_out() {
        for stalled in [1, 0] {
            let clock = racer_io::SimClock::new(201);
            let env = racer_io::Env::new(racer_io::Driver::Uring, clock.ctx(0));
            let mut f = Fixture::new(&env, Some(1), stalled, false).bounded(&env, 201, 60, 24);
            f.policy = f.policy.with_attempt_timeout(Duration::from_secs(1));
            if stalled == 0 {
                // Rank 0 refuses at once: a transport failure, not a timeout.
                f.peers.fail_pages.set(true);
            }
            let rank0 = f.candidates.ordered[0].clone();
            let result = f.resolve_page(&clock, stalled != 0);
            let calls = f.peers.calls.borrow();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].destination, rank0);
            assert!(!calls[0].copy, "rank 1 delegates with an Acquire");
            if stalled != 0 {
                assert!(matches!(result, Err(Error::Unavailable)));
            } else {
                assert!(matches!(result, Ok(CandidateResolution::Origin(_))));
            }
            assert_eq!(f.scope.check(), Ok(()));
        }
    }

    /// An owner leaves the fetch to a rank 0 that accepts its probe and stays silent, however
    /// often it asks; once this node holds rank 0 silent (its ping went unanswered), the next
    /// probe of rank 0 fails at once and the owner fetches. A hung rank 0 costs at most this one
    /// extra origin fetch.
    #[test]
    fn owner_page_walk_waits_for_a_silent_rank_zero_until_it_is_held_silent() {
        let clock = racer_io::SimClock::new(205);
        let env = racer_io::Env::new(racer_io::Driver::Uring, clock.ctx(0));
        let mut f = Fixture::new(&env, Some(1), 3, false).bounded(&env, 205, 3, 24);
        f.policy = f.policy.with_attempt_timeout(Duration::from_secs(1));
        let rank0 = f.candidates.ordered[0].clone();
        // Rank 0 accepts and stays silent: leave the fetch to it, every time.
        for (seed, request) in [(205, 3), (207, 60), (208, 60)] {
            f = f.bounded(&env, seed, request, 24);
            let result = f.resolve_page(&clock, true);
            assert!(matches!(result, Err(Error::Unavailable)), "{seed}");
            clock.advance(Duration::from_secs(3));
        }
        let calls = f.peers.calls.borrow().len();
        assert_eq!(calls, 3);
        // The timeouts asked a ping; it goes unanswered, so rank 0 is held silent.
        let health = f.policy.link_health();
        let now = clock.now();
        let due = health.due_pings(now, 16);
        assert!(due.iter().any(|(peer, _)| peer == &rank0), "{due:?}");
        assert!(health.ping_outcome(&rank0, Some(false), now));
        f = f.bounded(&env, 209, 60, 24);
        let result = f.resolve_page(&clock, false);
        assert!(matches!(result, Ok(CandidateResolution::Origin(_))));
        // The silent rank 0 was not asked again.
        assert_eq!(f.peers.calls.borrow().len(), calls);
    }

    /// Rank 0 itself answering an owner's delegation that its fetch failed gives the owner
    /// origin authority, every time: no failure hold leaves retries to rank 0.
    #[test]
    fn owner_fetches_when_rank_zero_reports_its_own_failure() {
        let clock = racer_io::SimClock::new(209);
        let env = racer_io::Env::new(racer_io::Driver::Uring, clock.ctx(0));
        let mut f = Fixture::new(&env, Some(1), 0, false).bounded(&env, 209, 60, 24);
        f.policy = f.policy.with_attempt_timeout(Duration::from_secs(1));
        f.peers.pages_unavailable.set(true);
        let rank0 = f.candidates.ordered[0].clone();
        for request in 210..214 {
            f = std::mem::replace(&mut f, Fixture::new(&env, Some(1), 0, false))
                .bounded(&env, request, 60, 24);
            assert!(matches!(
                f.resolve_page(&clock, false),
                Ok(CandidateResolution::Origin(_))
            ));
        }
        let calls = f.peers.calls.borrow();
        assert_eq!(calls.len(), 4);
        assert!(calls.iter().all(|c| c.destination == rank0 && !c.copy));
    }

    /// A reader whose probe of an owner
    /// went unanswered visits that owner after the page's other owners on
    /// its next walk, instead of first again (`Spread` is deterministic per
    /// requester and page); an answer from it restores its place.
    #[test]
    fn reader_visits_an_owner_that_left_it_unanswered_after_the_others() {
        let clock = racer_io::SimClock::new(209);
        let env = racer_io::Env::new(racer_io::Driver::Uring, clock.ctx(0));
        let mut f = Fixture::new(&env, None, 1, false).bounded(&env, 209, 60, 24);
        f.policy = f
            .policy
            .with_attempt_timeout(Duration::from_secs(1))
            .with_replica_selection(crate::read::candidates::ReplicaSelection::Spread);
        // No minimum wait, so the scripted timeout counts.
        f.policy
            .link_health()
            .set_silence(Duration::ZERO, Duration::from_secs(1));
        let _ = f.resolve_page(&clock, true);
        let first = f.visited(0);
        assert!(first.len() >= 2, "{first:?}");
        let hung = first[0].clone();
        assert_eq!(
            f.policy.link_health().answering(&hung),
            racer_core::read::Answering::Unanswered
        );
        // The next walk visits it last: everyone else answered.
        let before = f.peers.calls.borrow().len();
        f = f.bounded(&env, 210, 60, 24);
        let _ = f.resolve_page(&clock, false);
        let second = f.visited(before);
        assert_eq!(second.last(), Some(&hung), "{first:?} then {second:?}");
        assert_ne!(second[0], hung);
        // It answered this time: its place is restored.
        assert_eq!(
            f.policy.link_health().answering(&hung),
            racer_core::read::Answering::Answers
        );
        let before = f.peers.calls.borrow().len();
        f = f.bounded(&env, 211, 60, 24);
        let _ = f.resolve_page(&clock, false);
        assert_eq!(f.visited(before)[0], hung);
    }

    /// An owner that itself shed a reader's
    /// request (a signed `Overloaded`, as a hot page's owner does) is busy,
    /// not hung. The reader's next walks visit it after the page's other
    /// owners for the quiet time (half a request timeout), without a ping,
    /// instead of first again (`Spread` is deterministic per requester and
    /// page, so a retried read repeated the shed walk). Any other answer
    /// from it, or the quiet time passing, restores its place.
    #[test]
    fn reader_visits_an_owner_that_shed_it_after_the_others() {
        use racer_core::read::Answering;
        let clock = racer_io::SimClock::new(212);
        let sim_env = clock.ctx(0);
        let env = racer_io::Env::new(racer_io::Driver::Uring, sim_env.clone());
        let sim_ctx = sim_env.clone();
        let mut f = Fixture::new(&env, None, 0, false).bounded(&env, 212, 60, 24);
        f.policy = f
            .policy
            .with_attempt_timeout(Duration::from_secs(1))
            .with_replica_selection(crate::read::candidates::ReplicaSelection::Spread);
        f.policy
            .link_health()
            .set_silence(Duration::from_secs(5), Duration::from_secs(1));
        // Without a shed, the first owner visited.
        let _ = f.resolve_page(&clock, false);
        let usual = f.visited(0);
        let busy = usual[0].clone();
        assert_eq!(f.policy.link_health().answering(&busy), Answering::Answers);
        // It sheds this time: busy, alive, never pinged.
        f.peers.shed_pages.set(1);
        let before = f.peers.calls.borrow().len();
        f = f.bounded(&env, 213, 60, 24);
        let _ = f.resolve_page(&clock, false);
        assert_eq!(f.visited(before)[0], busy);
        assert_eq!(
            f.policy.link_health().answering(&busy),
            Answering::Unanswered
        );
        assert!(!f.policy.link_health().silent(&busy));
        assert!(
            f.policy
                .link_health()
                .due_pings(sim_ctx.clock.now(), 16)
                .is_empty()
        );
        // The next walk visits it last; it answers, which restores its place.
        let before = f.peers.calls.borrow().len();
        f = f.bounded(&env, 214, 60, 24);
        let _ = f.resolve_page(&clock, false);
        let next = f.visited(before);
        assert_ne!(next[0], busy, "{usual:?} then {next:?}");
        assert_eq!(next.last(), Some(&busy), "{usual:?} then {next:?}");
        assert_eq!(f.policy.link_health().answering(&busy), Answering::Answers);
        // A shed is forgotten after the quiet time without another answer.
        f.peers.shed_pages.set(1);
        f = f.bounded(&env, 215, 60, 24);
        let _ = f.resolve_page(&clock, false);
        assert_eq!(
            f.policy.link_health().answering(&busy),
            Answering::Unanswered
        );
        clock.advance(Duration::from_secs(5));
        assert_eq!(f.policy.link_health().answering(&busy), Answering::Answers);
        let before = f.peers.calls.borrow().len();
        f = f.bounded(&env, 216, 60, 24);
        let _ = f.resolve_page(&clock, false);
        assert_eq!(f.visited(before)[0], busy);
    }

    #[test]
    fn candidate_final_remaining_copy_and_origin_miss_only_at_final_boundary() {
        let clock = racer_io::SimClock::new(200);
        let env = racer_io::Env::new(racer_io::Driver::Uring, clock.ctx(0));
        let mut f = Fixture::new(&env, Some(1), 1, true).bounded(&env, 200, 60, 24);
        let failures = crate::telemetry::Failures::default();
        f.policy = f
            .policy
            .with_observer(failures.observer(crate::model::WorkerId(4)))
            .with_attempt_timeout(Duration::from_secs(1));
        let operation = PeerOperation::Page {
            page: crate::model::PageId {
                version: ObjectVersion {
                    object: f.context.object.clone(),
                    etag: StrongEtag::test_value("secret-etag"),
                },
                number: PageNumber(0),
            },
            mode: FetchMode::Acquire,
        };
        let candidates = Candidates {
            membership: f.candidates.membership.clone(),
            ordered: f.candidates.ordered.clone(),
        };
        // A metadata walk: rank 1 takes origin authority from rank 0's
        // timeout. (A page walk leaves the fetch to rank 0 instead; see `owner_page_walk_leaves_the_fetch_to_a_rank_zero_that_times_out`.)
        let mut resolve = f.policy.resolve_with_budget(
            candidates,
            &f.context,
            f.operation(),
            &f.scope,
            &mut f.budget,
        );
        assert!(poll(resolve.as_mut()).is_pending());
        clock.advance(Duration::from_secs(2));
        let Poll::Ready(Ok(CandidateResolution::Origin(authority))) = poll(resolve.as_mut()) else {
            panic!("origin authority")
        };
        drop(resolve);
        let mut text = String::new();
        failures.write_candidate_final(&mut text).unwrap();
        assert!(text.contains("total=0 retained=0"));
        assert_eq!(f.policy.origin_miss_error(&authority), Error::Unavailable);
        assert_eq!(
            f.policy
                .final_origin_miss(&authority, &operation, &f.scope, &f.budget),
            Error::Unavailable
        );
        text.clear();
        failures.write_candidate_final(&mut text).unwrap();
        assert!(text.contains("site=OriginMiss"), "{text}");
        assert!(text.contains("stop=Some(DeadlineExceeded)"), "{text}");
        assert!(!text.contains("secret-etag"));
        f.budget = AcquisitionBudget::new(f.scope.deadline.0, 0);
        let mut remaining = f.policy.remaining_copy(
            &f.candidates,
            &f.context,
            &operation,
            &f.scope,
            &mut f.budget,
        );
        assert!(matches!(
            poll(remaining.as_mut()),
            Poll::Ready(Err(Error::Unavailable))
        ));
        drop(remaining);
        text.clear();
        failures.write_candidate_final(&mut text).unwrap();
        assert!(text.contains("total=2 retained=2"), "{text}");
        assert!(text.contains("site=RemainingCopy"), "{text}");
    }

    #[test]
    fn retries_get_independent_local_caps_but_never_extend_overall_authority() {
        let clock = racer_io::SimClock::new_at(101, Instant::now(), std::time::SystemTime::now());
        let env = racer_io::Env::new(racer_io::Driver::Uring, clock.ctx(0));
        let mut f = Fixture::new(&env, None, 3, false).bounded(&env, 101, 15, 24);
        let original = f.scope.deadline.0;
        f.policy = f.policy.with_attempt_timeout(Duration::from_secs(6));
        let operation = f.operation();
        let mut resolve = Box::pin(f.policy.resolve_with_budget(
            f.candidates,
            &f.context,
            operation,
            &f.scope,
            &mut f.budget,
        ));
        assert!(poll(resolve.as_mut()).is_pending());
        for (index, seconds) in [6, 6, 3].into_iter().enumerate() {
            assert_eq!(f.peers.calls.borrow().len(), index + 1);
            let child = f.peers.calls.borrow()[index].scope.clone();
            for _ in 1..seconds {
                clock.advance(Duration::from_secs(1));
                child.candidate_progress().unwrap();
                assert!(poll(resolve.as_mut()).is_pending());
            }
            clock.advance(Duration::from_secs(1));
            assert_eq!(child.candidate_progress(), Err(Error::DeadlineExceeded));
            let result = poll(resolve.as_mut());
            if index < 2 {
                assert!(result.is_pending());
                assert_eq!(f.scope.check(), Ok(()));
            } else {
                assert!(matches!(result, Poll::Ready(Err(Error::DeadlineExceeded))));
            }
            assert!(child.cancellation.is_canceled());
        }
        drop(resolve);
        let calls = f.peers.calls.borrow();
        assert!(
            calls
                .iter()
                .all(|call| call.signed_deadline == original && call.scope.deadline.0 == original)
        );
        assert_eq!(
            calls.iter().map(|call| call.attempts + 1).sum::<u32>() + f.budget.remaining_attempts(),
            16
        );
        assert_eq!(f.budget.deadline(), original);
        assert!(!f.scope.cancellation.is_canceled());
    }

    #[test]
    fn stalled_first_candidate_drains_before_healthy_fallback_without_new_credits() {
        let env = racer_io::Env::host();
        let mut f = Fixture::new(&env, None, 1, true);
        f.peers.fenced.set(false);
        let operation = f.operation();
        let mut resolve = Box::pin(f.policy.resolve_with_budget(
            f.candidates,
            &f.context,
            operation,
            &f.scope,
            &mut f.budget,
        ));
        assert!(poll(resolve.as_mut()).is_pending());
        let deadline = f.peers.calls.borrow()[0].scope.body_deadlines.unwrap().1;
        assert!(deadline < f.scope.deadline.0);
        assert_eq!(
            f.peers.calls.borrow()[0].scope.body_deadlines,
            Some((f.scope.deadline.0, deadline))
        );
        expire(deadline);
        assert!(poll(resolve.as_mut()).is_pending());
        assert_eq!(
            f.peers.calls.borrow().len(),
            1,
            "must wait for completion fence"
        );
        assert!(f.peers.calls.borrow()[0].scope.cancellation.is_canceled());
        assert_eq!(f.scope.check(), Ok(()), "attempt must not cancel parent");
        f.peers.fenced.set(true);
        let Poll::Ready(Ok(CandidateResolution::Copy(response))) = poll(resolve.as_mut()) else {
            panic!("healthy fallback must succeed")
        };
        assert!(matches!(response.response(), PeerResponse::Metadata(m) if m.length == 17));
        drop(resolve);
        let calls = f.peers.calls.borrow();
        assert_eq!(calls.len(), 2, "late first success must be discarded");
        assert!(calls.iter().all(|c| !c.copy));
        assert_eq!(
            calls.iter().map(|c| c.attempts + 1).sum::<u32>() + f.budget.remaining_attempts(),
            16
        );
        assert_eq!(f.budget.deadline(), f.scope.deadline.0);
    }

    #[test]
    fn stalled_predecessors_leave_local_origin_time_and_credit() {
        let env = racer_io::Env::host();
        let mut f = Fixture::new(&env, Some(2), 2, false);
        let ordered = f.candidates.ordered.clone();
        let operation = f.operation();
        let mut resolve = Box::pin(f.policy.resolve_with_budget(
            f.candidates,
            &f.context,
            operation,
            &f.scope,
            &mut f.budget,
        ));
        assert!(poll(resolve.as_mut()).is_pending());
        expire(f.peers.calls.borrow()[0].scope.body_deadlines.unwrap().1);
        assert!(poll(resolve.as_mut()).is_pending());
        expire(f.peers.calls.borrow()[1].scope.body_deadlines.unwrap().1);
        let Poll::Ready(Ok(CandidateResolution::Origin(authority))) = poll(resolve.as_mut()) else {
            panic!("local origin must retain an opportunity")
        };
        authority
            .validate(&f.context.object, PageNumber(0))
            .unwrap();
        assert_eq!(f.policy.origin_miss_error(&authority), Error::Unavailable);
        drop(resolve);
        let calls = f.peers.calls.borrow();
        assert_eq!(
            calls
                .iter()
                .map(|c| c.destination.clone())
                .collect::<Vec<_>>(),
            ordered[..2]
        );
        assert!(calls.iter().all(|c| c.copy && c.attempts == 0));
        assert_eq!(f.budget.remaining_attempts(), 14);
        assert_eq!(f.scope.check(), Ok(()));
        assert_eq!(
            f.budget.begin_attempt(Instant::now(), f.scope.deadline.0),
            Ok(f.scope.deadline.0)
        );
    }

    #[test]
    fn remaining_copy_slices_time_for_later_healthy_copy() {
        let env = racer_io::Env::host();
        let mut f = Fixture::new(&env, Some(0), 1, false);
        let operation = f.operation();
        let mut resolve = Box::pin(f.policy.remaining_copy(
            &f.candidates,
            &f.context,
            &operation,
            &f.scope,
            &mut f.budget,
        ));
        assert!(poll(resolve.as_mut()).is_pending());
        let deadline = f.peers.calls.borrow()[0].scope.body_deadlines.unwrap().1;
        assert!(deadline < f.scope.deadline.0);
        expire(deadline);
        assert!(matches!(poll(resolve.as_mut()), Poll::Ready(Ok(Some(_)))));
        drop(resolve);
        assert_eq!(f.peers.calls.borrow().len(), 2);
        assert!(
            f.peers
                .calls
                .borrow()
                .iter()
                .all(|c| c.copy && c.attempts == 0)
        );
        assert_eq!(f.budget.remaining_attempts(), 14);
    }

    #[test]
    fn exhausted_overall_budget_is_terminal_even_while_parent_scope_is_live() {
        let env = racer_io::Env::host();
        let mut f = Fixture::new(&env, None, 3, false);
        let overall = Instant::now() + Duration::from_millis(120);
        f.budget = AcquisitionBudget::new(overall, 16);
        let operation = f.operation();
        let mut resolve = Box::pin(f.policy.resolve_with_budget(
            f.candidates,
            &f.context,
            operation,
            &f.scope,
            &mut f.budget,
        ));
        assert!(poll(resolve.as_mut()).is_pending());
        assert_eq!(f.peers.calls.borrow()[0].scope.deadline.0, overall);
        expire(overall);
        assert!(matches!(
            poll(resolve.as_mut()),
            Poll::Ready(Err(Error::DeadlineExceeded))
        ));
        drop(resolve);
        assert_eq!(f.peers.calls.borrow().len(), 1);
        assert_eq!(f.budget.remaining_attempts(), 10);
        assert_eq!(f.scope.check(), Ok(()));
    }

    #[test]
    fn all_stalled_candidates_stop_at_original_deadline_without_refunding_credits() {
        let env = racer_io::Env::host();
        let mut f = Fixture::new(&env, None, 3, false);
        f.scope.deadline.0 = Instant::now() + Duration::from_millis(120);
        let operation = f.operation();
        let mut resolve = Box::pin(f.policy.resolve_with_budget(
            f.candidates,
            &f.context,
            operation,
            &f.scope,
            &mut f.budget,
        ));
        for index in 0..3 {
            assert!(poll(resolve.as_mut()).is_pending());
            let deadline = f.peers.calls.borrow()[index]
                .scope
                .body_deadlines
                .unwrap()
                .1;
            assert!(deadline <= f.scope.deadline.0);
            expire(deadline);
        }
        assert!(matches!(
            poll(resolve.as_mut()),
            Poll::Ready(Err(Error::DeadlineExceeded))
        ));
        drop(resolve);
        assert_eq!(f.peers.calls.borrow().len(), 3);
        assert_eq!(f.budget.remaining_attempts(), 0);
        assert!(!f.scope.cancellation.is_canceled());
    }

    #[test]
    fn parent_cancellation_cancels_child_but_waits_for_fence_without_fallback() {
        let env = racer_io::Env::host();
        let mut f = Fixture::new(&env, None, 1, false);
        f.peers.fenced.set(false);
        let membership = std::sync::Arc::downgrade(&f.candidates.membership);
        let operation = f.operation();
        let mut resolve = Box::pin(f.policy.resolve_with_budget(
            f.candidates,
            &f.context,
            operation,
            &f.scope,
            &mut f.budget,
        ));
        assert!(poll(resolve.as_mut()).is_pending());
        f.scope.cancel().unwrap();
        assert!(poll(resolve.as_mut()).is_pending());
        assert!(f.peers.calls.borrow()[0].scope.cancellation.is_canceled());
        assert!(
            membership.upgrade().is_some(),
            "cancellation is not a membership completion fence"
        );
        f.peers.fenced.set(true);
        assert!(matches!(
            poll(resolve.as_mut()),
            Poll::Ready(Err(Error::Canceled))
        ));
        drop(resolve);
        assert!(
            membership.upgrade().is_none(),
            "completion releases the operation lease"
        );
        assert_eq!(f.peers.calls.borrow().len(), 1);
    }

    #[test]
    fn expired_budget_cannot_mint_local_origin_authority_or_spend_credits() {
        let env = racer_io::Env::host();
        let mut f = Fixture::new(&env, Some(0), 0, false);
        f.budget = AcquisitionBudget::new(Instant::now(), 16);
        let operation = f.operation();
        let result = futures::executor::block_on(f.policy.resolve_with_budget(
            f.candidates,
            &f.context,
            operation,
            &f.scope,
            &mut f.budget,
        ));
        assert!(matches!(result, Err(Error::DeadlineExceeded)));
        assert!(f.peers.calls.borrow().is_empty());
        assert_eq!(f.budget.remaining_attempts(), 16);
    }

    #[test]
    fn direct_byte_credits_follow_the_published_page_size() {
        use racer_wire::object::PageSize;
        let small = PageSize::new(64 * 1024).unwrap();
        assert_eq!(crate::read::direct_byte_credits(4, small), 4 * 64 * 1024);
        assert_eq!(
            crate::read::direct_byte_credits(4, PageSize::MAX),
            4 * crate::model::PAGE_BYTES
        );
        assert_eq!(
            crate::read::direct_byte_credits(usize::MAX, PageSize::MAX),
            u64::MAX
        );
    }
}
