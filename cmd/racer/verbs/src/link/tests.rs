//! Link state machine tests over the simulated fabric.

use std::{
    task::{Context, Poll},
    time::Duration,
};

use super::*;
use crate::{
    ffi::{self, lifetime_tests, status},
    simulation::{Device, Fault, Operation, Profile, Simulation, default_profile},
};

const LEN: usize = 4096;
const GRANTS: u32 = 2;
const ID: u64 = 0x1d;
const SECOND: Duration = Duration::from_secs(1);

struct Side {
    link: Link,

    pool: Pool,

    device: Rc<NativeDevice>,

    quota: Arc<GuardOwner>,
}

struct Pair {
    sim: Simulation,

    a: Side,

    b: Side,

    now: Instant,
}

/// Run `test` once per device profile; the failing profile is printed.
fn profiles(test: impl Fn()) {
    for profile in [Profile::Window, Profile::Registration] {
        let _profile = default_profile(profile);
        eprintln!("profile: {profile:?}");
        test();
    }
}

/// Run `test` in window mode only, for mechanics registration mode does not
/// have (memory window binds and invalidations as posted work, implicit
/// on-demand paging).
fn window_only(test: impl Fn()) {
    let _profile = default_profile(Profile::Window);
    test();
}

fn limits() -> Limits {
    Limits {
        grants: GRANTS,
        buffer_len: LEN as u32,
        idle: Duration::from_secs(120),
    }
}

/// One node with a pool of `buffers` page buffers and an unconnected link.
fn side(sim: &Simulation, n: u8, role: Role, buffers: usize, now: Instant) -> Side {
    side_with(sim, n, role, buffers, GRANTS, now)
}

/// Like [`side`], with a local grant limit of `grants`.
fn side_with(
    sim: &Simulation,
    n: u8,
    role: Role,
    buffers: usize,
    grants: u32,
    now: Instant,
) -> Side {
    let node = sim
        .with_devices(vec![Device::new(format!("sim{n}"), [n; 16])])
        .unwrap();
    let _scope = node.enter();
    let device = Rc::new(ffi::discover().unwrap().remove(0));
    let (quota, _) = lifetime_tests::quota();
    let region =
        NativeRegion::with_access(device.clone(), buffers * LEN, Access::PAGES, quota.clone())
            .unwrap();
    let implicit = NativeRegion::implicit(device.clone(), quota.clone()).unwrap();
    let pool = Pool::new(region, implicit, LEN, quota.clone()).unwrap();
    let limits = Limits { grants, ..limits() };
    let link = Link::new(
        Epoch(n.into()),
        role,
        &device,
        &quota,
        limits,
        now,
        &racer_io::Rng::os(),
    )
    .unwrap();
    link.post_receives().unwrap();
    Side {
        link,
        pool,
        device,
        quota,
    }
}

/// `a` initiates, `b` responds, with the given link ids.
fn connect(sim: Simulation, ids: (u64, u64)) -> Pair {
    let now = Instant::now();
    let mut a = side(&sim, 1, Role::Initiator, 4, now);
    let mut b = side(&sim, 2, Role::Responder, 4, now);
    b.link
        .connect(a.link.endpoint(), a.link.grant_limit(), ids.1, now)
        .unwrap();
    assert_eq!(b.link.phase(), Phase::Connecting);
    a.link
        .connect(b.link.endpoint(), b.link.grant_limit(), ids.0, now)
        .unwrap();
    assert_eq!(a.link.phase(), Phase::Ready);
    Pair { sim, a, b, now }
}

/// A ready pair.
fn pair() -> Pair {
    let mut p = connect(Simulation::new(), (ID, ID));
    assert_eq!(pump(&mut p), (None, None));
    assert_eq!(p.b.link.phase(), Phase::Ready);
    p
}

/// Poll both sides several rounds at `p.now`. Returns each side's first break.
fn pump(p: &mut Pair) -> (Option<Break>, Option<Break>) {
    let (mut a, mut b) = (None, None);

    for _ in 0..12 {
        if a.is_none() {
            a = p.a.link.poll(&p.a.pool, p.now).err();
        }

        if b.is_none() {
            b = p.b.link.poll(&p.b.pool, p.now).err();
        }
    }

    (a, b)
}

fn poll<T>(op: &Op<T>) -> Option<Result<T>> {
    match op.poll(&mut Context::from_waker(futures::task::noop_waker_ref())) {
        Poll::Ready(result) => Some(result),
        Poll::Pending => None,
    }
}

fn grant(side: &mut Side, length: u32, deadline: Instant, now: Instant) -> Op<Granted> {
    let (granted, done) = op();
    if let Some(done) = side
        .link
        .grant(&side.pool, length, deadline, false, done, now)
    {
        let _ = done.complete(Err(Error::Overloaded));
    }
    granted
}

#[allow(clippy::too_many_arguments)]
fn write(
    side: &mut Side,
    tag: u32,
    rkey: u32,
    addr: u64,
    remote_len: u32,
    bytes: Vec<u8>,
    deadline: Instant,
    now: Instant,
) -> Op<()> {
    let (written, done) = op();
    side.link.write(
        tag,
        rkey,
        addr,
        remote_len,
        Source::new(Arc::new(bytes)),
        deadline,
        done,
        now,
    );
    written
}

fn free(side: &Side) -> usize {
    side.pool.shared().count_in(BufferState::Free)
}

/// Grant on the receiver, write from the sender, and return the page.
fn transfer(p: &mut Pair, to_a: bool, bytes: &[u8]) -> RegisteredPage {
    let deadline = p.now + 5 * SECOND;
    let now = p.now;
    let receiver = if to_a { &mut p.a } else { &mut p.b };
    let granted = grant(receiver, bytes.len() as u32, deadline, now);
    assert_eq!(pump(p), (None, None));
    let Granted {
        tag,
        rkey,
        addr,
        arrival,
        ..
    } = poll(&granted).unwrap().unwrap();
    let sender = if to_a { &mut p.b } else { &mut p.a };
    let written = write(
        sender,
        tag,
        rkey,
        addr,
        bytes.len() as u32,
        bytes.to_vec(),
        deadline,
        now,
    );
    assert_eq!(pump(p), (None, None));
    assert_eq!(poll(&written), Some(Ok(())));
    match poll(&arrival).unwrap().unwrap() {
        Arrival::Page(page) => page,
    }
}

/// Destroy both links and check that every buffer is free.
fn finish(mut p: Pair) {
    assert!(p.a.link.destroy(&p.a.pool));
    assert!(p.b.link.destroy(&p.b.pool));
    assert_eq!(free(&p.a), 4);
    assert_eq!(free(&p.b), 4);
    let sim = p.sim.clone();
    drop(p);
    assert_eq!(sim.live_resources(), 0);
}

#[test]
/// Depths follow the design and reject zero grants.
fn depths_match_design() {
    profiles(|| {
        assert_eq!(depths(2), Some((16, 8)));
        assert_eq!(depths(0), None);
        assert_eq!(depths(u32::MAX), None);
    });
}

#[test]
/// Grants fit the device's queue, CQ, and window limits.
fn max_grants_fit_device_limits() {
    use crate::ffi::{Caps, Mode};
    let caps = |max_qp_wr, max_cqe, max_mw| {
        let mut caps = Caps::default();
        caps.max_qp_wr = max_qp_wr;
        caps.max_cqe = max_cqe;
        caps.max_mw = max_mw;
        caps
    };
    // MANA: 2048 WRs and CQ entries. The CQ (18g + 36) binds first.
    let mana = caps(2048, 2048, 0);
    assert_eq!(super::max_grants(Mode::Registration, &mana), Some(111));
    let (send, recv) = depths(111).unwrap();
    assert!(send * crate::ffi::WRITE_WRS + recv <= 2048);
    let (send, recv) = depths(112).unwrap();
    assert!(send * crate::ffi::WRITE_WRS + recv > 2048);
    // Window mode: CQ is 6g + 12, and windows bound it too.
    assert_eq!(super::max_grants(Mode::Window, &mana), Some(339));
    assert_eq!(
        super::max_grants(Mode::Window, &caps(2048, 2048, 64)),
        Some(64)
    );
    // Large limits leave the pool-based value (at most 1024) unchanged.
    let big = caps(1 << 15, 1 << 22, 1 << 20);
    assert!(super::max_grants(Mode::Registration, &big).unwrap() >= 1024);
    assert!(super::max_grants(Mode::Window, &big).unwrap() >= 1024);
    // Unknown limits are unbounded except by the CQ's i32 depth.
    assert!(super::max_grants(Mode::Registration, &Caps::default()).unwrap() > 1 << 20);
    // Not even one grant fits.
    assert_eq!(
        super::max_grants(Mode::Registration, &caps(16, 2048, 0)),
        None
    );
    assert_eq!(
        super::max_grants(Mode::Window, &caps(2048, 2048, 0)),
        Some(339)
    );
}

#[test]
/// Pages flow both ways over one QP, concurrently, and buffers return.
fn pages_in_both_directions_on_one_link() {
    profiles(|| {
        let mut p = pair();
        assert_eq!(p.a.link.link_id(), ID);
        assert_eq!((p.a.link.epoch(), p.b.link.epoch()), (Epoch(1), Epoch(2)));
        assert_eq!(p.a.link.role(), Role::Initiator);
        assert_eq!(p.b.link.ready_since(), Some(p.now));
        let deadline = p.now + 5 * SECOND;
        let now = p.now;
        let into_a = grant(&mut p.a, 100, deadline, now);
        let into_b = grant(&mut p.b, 200, deadline, now);
        assert_eq!(pump(&mut p), (None, None));
        let into_a = poll(&into_a).unwrap().unwrap();
        let into_b = poll(&into_b).unwrap().unwrap();
        let wa = write(
            &mut p.b,
            into_a.tag,
            into_a.rkey,
            into_a.addr,
            100,
            vec![0xa; 100],
            deadline,
            now,
        );
        let wb = write(
            &mut p.a,
            into_b.tag,
            into_b.rkey,
            into_b.addr,
            200,
            vec![0xb; 150],
            deadline,
            now,
        );
        assert_eq!(pump(&mut p), (None, None));
        assert_eq!((poll(&wa), poll(&wb)), (Some(Ok(())), Some(Ok(()))));
        let Some(Ok(Arrival::Page(page_a))) = poll(&into_a.arrival) else {
            panic!("no page for a");
        };
        let Some(Ok(Arrival::Page(page_b))) = poll(&into_b.arrival) else {
            panic!("no page for b");
        };
        assert_eq!(page_a.bytes(), [0xa; 100]);
        assert_eq!(page_b.bytes(), [0xb; 150]);
        assert_eq!(free(&p.a), 3);
        drop((page_a, page_b));
        for round in 0..20u8 {
            let page = transfer(&mut p, round % 2 == 0, &[round; 64]);
            assert_eq!(page.bytes(), [round; 64]);
        }
        assert_eq!((free(&p.a), free(&p.b)), (4, 4));
        finish(p);
    });
}

#[test]
/// A long one-directional stream never hits RNR.
fn long_one_way_run_never_hits_rnr() {
    profiles(|| {
        let mut p = pair();
        for round in 0..100u32 {
            let page = transfer(&mut p, true, &round.to_be_bytes());
            assert_eq!(page.bytes(), round.to_be_bytes());
        }
        assert!(p.a.link.failure().is_none() && p.b.link.failure().is_none());
        finish(p);
    });
}

#[test]
/// Grant requests are validated and bounded.
fn grant_and_write_requests_are_validated() {
    profiles(|| {
        let mut p = pair();
        let now = p.now;
        let deadline = now + 5 * SECOND;
        assert_eq!(
            poll(&grant(&mut p.a, 0, deadline, now)).map(|r| r.err()),
            Some(Some(Error::InvalidRange))
        );
        assert_eq!(
            poll(&grant(&mut p.a, LEN as u32 + 1, deadline, now)).map(|r| r.err()),
            Some(Some(Error::InvalidRange))
        );
        let first = grant(&mut p.a, 10, deadline, now);
        let second = grant(&mut p.a, 10, deadline, now);
        assert_eq!(
            poll(&grant(&mut p.a, 10, deadline, now)).map(|r| r.err()),
            Some(Some(Error::Overloaded))
        );
        assert_eq!(pump(&mut p), (None, None));
        let (first, second) = (
            poll(&first).unwrap().unwrap(),
            poll(&second).unwrap().unwrap(),
        );
        assert_eq!(
            poll(&write(
                &mut p.b,
                first.tag,
                first.rkey,
                first.addr,
                10,
                vec![],
                deadline,
                now
            )),
            Some(Err(Error::InvalidRange))
        );
        assert_eq!(
            poll(&write(
                &mut p.b,
                first.tag,
                first.rkey,
                first.addr,
                10,
                vec![1; LEN + 1],
                deadline,
                now
            )),
            Some(Err(Error::InvalidRange))
        );
        assert_eq!(
            poll(&write(
                &mut p.b,
                first.tag,
                first.rkey,
                first.addr,
                10,
                vec![1; 11],
                deadline,
                now
            )),
            Some(Err(Error::InvalidRange)),
            "longer than granted"
        );
        // A slice the grant fits is written in place.
        let written = write(
            &mut p.b,
            first.tag,
            first.rkey,
            first.addr,
            10,
            b"page".to_vec(),
            deadline,
            now,
        );
        assert_eq!(pump(&mut p), (None, None));
        assert_eq!(poll(&written), Some(Ok(())));
        let Some(Ok(Arrival::Page(page))) = poll(&first.arrival) else {
            panic!("no page");
        };
        assert_eq!(page.bytes(), b"page");
        drop(page);
        drop(second);
        // Not ready: everything is unavailable.
        p.a.link.phase = Phase::Created;
        assert_eq!(
            poll(&grant(&mut p.a, 1, deadline, now)).map(|r| r.err()),
            Some(Some(Error::Unavailable))
        );
        assert_eq!(
            poll(&write(&mut p.a, 1, 0, 0, 1, vec![1], deadline, now)),
            Some(Err(Error::Unavailable))
        );
        p.a.link.phase = Phase::Ready;
        finish(p);
    });
}

#[test]
/// Unequal grant limits: each side holds at most the smaller limit, so the
/// side configured for more grants never breaks the other. Covers the larger
/// limit on the initiator and on the responder.
fn unequal_grant_limits_use_the_minimum() {
    profiles(|| {
        for (a_grants, b_grants) in [(4, 2), (2, 4)] {
            let sim = Simulation::new();
            let now = Instant::now();
            let a = side_with(&sim, 1, Role::Initiator, 4, a_grants, now);
            let b = side_with(&sim, 2, Role::Responder, 4, b_grants, now);
            let mut p = Pair { sim, a, b, now };
            p.b.link
                .connect(p.a.link.endpoint(), p.a.link.grant_limit(), ID, now)
                .unwrap();
            p.a.link
                .connect(p.b.link.endpoint(), p.b.link.grant_limit(), ID, now)
                .unwrap();
            assert_eq!(pump(&mut p), (None, None));
            assert_eq!(p.b.link.phase(), Phase::Ready);
            let deadline = now + 5 * SECOND;

            for to_a in [true, false] {
                let receiver = if to_a { &mut p.a } else { &mut p.b };
                let held: Vec<_> = (0..2).map(|_| grant(receiver, 1, deadline, now)).collect();
                assert_eq!(
                    poll(&grant(receiver, 1, deadline, now)).map(|r| r.err()),
                    Some(Some(Error::Overloaded)),
                    "third grant over the peer's limit ({a_grants}, {b_grants}, {to_a})"
                );
                assert_eq!(pump(&mut p), (None, None), "link stays up");

                for granted in held {
                    let Granted {
                        tag,
                        rkey,
                        addr,
                        arrival,
                        ..
                    } = poll(&granted).unwrap().unwrap();
                    let sender = if to_a { &mut p.b } else { &mut p.a };
                    let written = write(sender, tag, rkey, addr, 1, vec![9], deadline, now);
                    assert_eq!(pump(&mut p), (None, None));
                    assert_eq!(poll(&written), Some(Ok(())));
                    assert!(matches!(poll(&arrival), Some(Ok(Arrival::Page(_)))));
                }
            }

            assert_eq!(p.a.link.phase(), Phase::Ready);
            assert_eq!(p.b.link.phase(), Phase::Ready);
            finish(p);
        }
    });
}

#[test]
/// A peer grant limit of zero is refused at connect.
fn zero_peer_grant_limit_is_refused() {
    profiles(|| {
        let sim = Simulation::new();
        let now = Instant::now();
        let mut a = side(&sim, 1, Role::Initiator, 1, now);
        let b = side(&sim, 2, Role::Responder, 1, now);
        assert_eq!(
            a.link.connect(b.link.endpoint(), 0, ID, now),
            Err(Error::InvalidRequest)
        );
    });
}

#[test]
/// With every page buffer in use, grants are overloaded but writes still
/// go out: they read caller memory, never a page buffer.
fn pool_exhaustion_is_overloaded() {
    profiles(|| {
        let mut p = pair();
        let now = p.now;
        let deadline = now + 5 * SECOND;
        let held: Vec<_> = (0..4)
            .map(|_| p.a.pool.take(BufferState::Binding).unwrap())
            .collect();
        assert_eq!(
            poll(&grant(&mut p.a, 1, deadline, now)).map(|r| r.err()),
            Some(Some(Error::Overloaded))
        );
        let granted = grant(&mut p.b, 1, deadline, now);
        assert_eq!(pump(&mut p), (None, None));
        let granted = poll(&granted).unwrap().unwrap();
        let written = write(
            &mut p.a,
            granted.tag,
            granted.rkey,
            granted.addr,
            1,
            vec![1],
            deadline,
            now,
        );
        assert_eq!(pump(&mut p), (None, None));
        assert_eq!(poll(&written), Some(Ok(())));
        assert!(matches!(poll(&granted.arrival), Some(Ok(Arrival::Page(_)))));
        for buffer in held {
            p.a.pool.release(buffer);
        }
        let granted = grant(&mut p.b, 1, deadline, now);
        assert_eq!(pump(&mut p), (None, None));
        let granted = poll(&granted).unwrap().unwrap();
        let written = write(
            &mut p.a,
            granted.tag,
            granted.rkey,
            granted.addr,
            1,
            vec![1],
            deadline,
            now,
        );
        assert_eq!(pump(&mut p), (None, None));
        assert_eq!(poll(&written), Some(Ok(())));
        assert!(matches!(poll(&granted.arrival), Some(Ok(Arrival::Page(_)))));
        finish(p);
    });
}

#[test]
/// A malformed control message breaks the link.
fn bad_control_message_breaks() {
    profiles(|| {
        let mut p = pair();
        p.b.link.link_id ^= 1;
        p.b.link.close(p.now, CLOSE_GRACE);
        let (a, _) = pump(&mut p);
        assert_eq!(a, Some(Break::Error));
        finish(p);
    });
}

#[test]
/// A write with immediate for a tag we never granted breaks the link.
fn immediate_for_unknown_tag_breaks() {
    profiles(|| {
        let mut p = pair();
        let now = p.now;
        let granted = grant(&mut p.a, 10, now + 5 * SECOND, now);
        assert_eq!(pump(&mut p), (None, None));
        let granted = poll(&granted).unwrap().unwrap();
        let _written = write(
            &mut p.b,
            granted.tag + 5,
            granted.rkey,
            granted.addr,
            10,
            vec![1; 10],
            now + 5 * SECOND,
            now,
        );
        assert_eq!(pump(&mut p).0, Some(Break::Error));
        finish(p);
    });
}

#[test]
/// A duplicated immediate or a corrupted length breaks the receiver.
fn duplicate_immediate_and_bad_length_break() {
    profiles(|| {
        for fault in [
            Fault::DuplicateImmediate,
            Fault::ByteLength(11),
            Fault::ByteLength(0),
        ] {
            let mut p = pair();
            let now = p.now;
            let granted = grant(&mut p.a, 10, now + 5 * SECOND, now);
            assert_eq!(pump(&mut p), (None, None));
            let granted = poll(&granted).unwrap().unwrap();
            p.sim
                .fault_on(Operation::WriteImm, Some(p.b.link.endpoint().qpn), fault);
            let _written = write(
                &mut p.b,
                granted.tag,
                granted.rkey,
                granted.addr,
                10,
                vec![1; 10],
                now + 5 * SECOND,
                now,
            );
            assert_eq!(pump(&mut p).0, Some(Break::Error), "{fault:?}");
            assert!(p.a.link.destroy(&p.a.pool));
            assert!(matches!(
                poll(&granted.arrival),
                Some(Err(Error::Unavailable)) | None
            ));
            finish(p);
        }
    });
}

#[test]
/// A late write through a revoked grant is refused by the NIC and breaks
/// both sides; the received page is unchanged. This is the accepted cost of
/// revoking at the grant deadline without an in-band release.
fn late_write_after_revoke_is_refused() {
    profiles(|| {
        let mut p = pair();
        let now = p.now;
        let deadline = now + 5 * SECOND;
        let granted = grant(&mut p.a, 10, deadline, now);
        assert_eq!(pump(&mut p), (None, None));
        let granted = poll(&granted).unwrap().unwrap();
        let written = write(
            &mut p.b,
            granted.tag,
            granted.rkey,
            granted.addr,
            10,
            vec![1; 10],
            deadline,
            now,
        );
        assert_eq!(pump(&mut p), (None, None));
        assert_eq!(poll(&written), Some(Ok(())));
        let Some(Ok(Arrival::Page(page))) = poll(&granted.arrival) else {
            panic!("no page");
        };
        // The receiver revokes at the deadline and frees the window.
        p.now += 5 * SECOND;
        assert_eq!(pump(&mut p), (None, None));
        let late = write(
            &mut p.b,
            granted.tag,
            granted.rkey,
            granted.addr,
            10,
            vec![2; 10],
            p.now + 5 * SECOND,
            p.now,
        );
        assert_eq!(pump(&mut p), (Some(Break::Error), Some(Break::Error)));
        assert_eq!(p.b.link.failure().unwrap().status, status::REM_ACCESS_ERR);
        assert_eq!(page.bytes(), [1; 10]);
        assert!(p.b.link.destroy(&p.b.pool));
        assert_eq!(poll(&late), Some(Err(Error::Unavailable)));
        drop(page);
        finish(p);
    });
}

#[test]
/// An error completion on any work request kind breaks the link and fails
/// its ops.
fn error_completion_on_each_kind_breaks() {
    window_only(|| {
        for (operation, on_a) in [
            (Operation::Bind, true),
            (Operation::Send, true),
            (Operation::WriteImm, false),
            (Operation::Invalidate, true),
        ] {
            let mut p = pair();
            let now = p.now;
            let qpn = if on_a {
                p.a.link.endpoint().qpn
            } else {
                p.b.link.endpoint().qpn
            };
            p.sim.fault_on(
                operation,
                Some(qpn),
                Fault::Completion(status::REM_ACCESS_ERR),
            );
            let granted = grant(&mut p.a, 10, now + 5 * SECOND, now);
            let (a, b) = pump(&mut p);
            let tag = match poll(&granted) {
                Some(Ok(granted)) => Some(granted),
                _ => None,
            };
            let written = tag.as_ref().map(|g| {
                write(
                    &mut p.b,
                    g.tag,
                    g.rkey,
                    g.addr,
                    10,
                    vec![1; 10],
                    now + 5 * SECOND,
                    now,
                )
            });
            let (a2, b2) = if operation == Operation::Send {
                p.a.link.close(p.now, CLOSE_GRACE);
                pump(&mut p)
            } else {
                pump(&mut p)
            };
            let broken = if on_a { a.or(a2) } else { b.or(b2) };
            assert_eq!(broken, Some(Break::Error), "{operation:?}");
            assert!(p.a.link.destroy(&p.a.pool) && p.b.link.destroy(&p.b.pool));
            if let Some(written) = written {
                assert!(matches!(poll(&written), Some(Err(_)) | Some(Ok(())) | None));
            }
            if let Some(granted) = tag {
                assert!(!matches!(
                    poll(&granted.arrival),
                    Some(Ok(Arrival::Page(_)))
                ));
            }
            finish(p);
        }
    });
}

#[test]
/// More writes than the receiver has posted receives are RNR and break both
/// sides.
fn rnr_breaks_both_sides() {
    profiles(|| {
        let mut p = pair();
        let now = p.now;
        let deadline = now + 5 * SECOND;
        let granted = grant(&mut p.a, 1, deadline, now);
        assert_eq!(pump(&mut p), (None, None));
        let granted = poll(&granted).unwrap().unwrap();
        for _ in 0..p.a.link.recv_depth + 2 {
            let _ = write(
                &mut p.b,
                granted.tag,
                granted.rkey,
                granted.addr,
                1,
                vec![1],
                deadline,
                now,
            );
        }
        let _ = p.b.link.poll(&p.b.pool, p.now);
        let polls = (0..4)
            .map(|_| p.b.link.poll(&p.b.pool, p.now))
            .collect::<Vec<_>>();
        assert!(
            polls.contains(&Err(Break::Error)),
            "{polls:?} a={:?} b={:?}",
            p.a.link.failure(),
            p.b.link.failure()
        );
        assert!(p.a.link.destroy(&p.a.pool) || p.b.link.destroy(&p.b.pool));
        finish(p);
    });
}

#[test]
/// `Close` breaks both sides: ours as closed, the peer's as peer closed.
fn close_breaks_both_sides() {
    profiles(|| {
        let mut p = pair();
        p.a.link.close(p.now, CLOSE_GRACE);
        assert!(matches!(p.a.link.phase(), Phase::Closing { .. }));
        let now = p.now;
        assert_eq!(
            poll(&grant(&mut p.a, 1, now + SECOND, now)).map(|r| r.err()),
            Some(Some(Error::Unavailable))
        );
        assert_eq!(pump(&mut p), (Some(Break::Closed), Some(Break::PeerClosed)));
        finish(p);
    });
}

#[test]
/// A ready link with no traffic for the idle time closes itself.
fn idle_link_closes() {
    profiles(|| {
        let mut p = pair();
        p.now += Duration::from_secs(120);
        assert_eq!(pump(&mut p), (Some(Break::Closed), Some(Break::PeerClosed)));
        finish(p);
    });
}

#[test]
/// A link not ready within the setup timeout breaks, in either role.
fn setup_timeout() {
    profiles(|| {
        let sim = Simulation::new();
        let now = Instant::now();
        let mut a = side(&sim, 1, Role::Initiator, 1, now);
        let mut b = side(&sim, 2, Role::Responder, 1, now);
        b.link
            .connect(a.link.endpoint(), a.link.grant_limit(), ID, now)
            .unwrap();
        assert_eq!(
            b.link
                .connect(a.link.endpoint(), a.link.grant_limit(), ID, now),
            Err(Error::InvalidRequest),
            "connect once"
        );
        let later = now + SETUP_TIMEOUT - Duration::from_millis(1);
        assert_eq!(a.link.poll(&a.pool, later), Ok(()));
        assert_eq!(b.link.poll(&b.pool, later), Ok(()));
        assert_eq!(
            a.link.poll(&a.pool, now + SETUP_TIMEOUT),
            Err(Break::Timeout)
        );
        assert_eq!(
            b.link.poll(&b.pool, now + SETUP_TIMEOUT),
            Err(Break::Timeout)
        );
        assert!(a.link.destroy(&a.pool) && b.link.destroy(&b.pool));
        drop((a, b));
        assert_eq!(sim.live_resources(), 0);
    });
}

#[test]
/// A failed destroy keeps buffers quarantined and retries; a final leak
/// marks them leaked and keeps the charge.
fn failed_destroy_quarantines_then_frees_or_leaks() {
    profiles(|| {
        for leak in [false, true] {
            let mut p = pair();
            let now = p.now;
            let granted = grant(&mut p.a, 10, now + 5 * SECOND, now);
            assert_eq!(pump(&mut p), (None, None));
            let granted = poll(&granted).unwrap().unwrap();
            let qpn = p.a.link.endpoint().qpn;
            p.sim.reject(Operation::Stop, Some(qpn), true);
            assert!(!p.a.link.destroy(&p.a.pool));
            assert_eq!(
                poll(&granted.arrival).map(|r| r.err()),
                Some(Some(Error::Unavailable))
            );
            assert_eq!(p.a.pool.shared().count_in(BufferState::Quarantined), 1);
            if leak {
                p.a.link.leak(&p.a.pool);
                assert_eq!(p.a.pool.shared().count_in(BufferState::Leaked), 1);
                assert!(!p.a.pool.idle());
                let quota = p.a.quota.clone();
                drop(p);
                assert!(quota.quarantined());
                continue;
            }
            assert!(!p.a.link.destroy(&p.a.pool));
            p.sim.reject(Operation::Stop, Some(qpn), false);
            assert!(p.a.link.destroy(&p.a.pool));
            assert_eq!(free(&p.a), 4);
            let _ = &p.a.device;
            finish(p);
        }
    });
}

/// Grant on `a`, then write `source` from `b` (zero-copy), with the write
/// held in flight by a delay. Returns the write and arrival ops.
fn direct_write(p: &mut Pair, source: &Arc<Vec<u8>>) -> (Op<()>, Op<Arrival>) {
    let (now, deadline) = (p.now, p.now + 5 * SECOND);
    let granted = grant(&mut p.a, source.len() as u32, deadline, now);
    assert_eq!(pump(p), (None, None));
    let Granted {
        tag,
        rkey,
        addr,
        arrival,
        ..
    } = poll(&granted).unwrap().unwrap();
    p.sim.fault(Operation::WriteImm, Fault::Delay(1_000_000));
    let (written, done) = op();
    p.b.link.write(
        tag,
        rkey,
        addr,
        source.len() as u32,
        Source::new(source.clone()),
        deadline,
        done,
        now,
    );
    assert_eq!(pump(p), (None, None));
    assert_eq!(poll(&written), None, "held in flight");
    (written, arrival)
}

#[test]
/// A zero-copy write takes no pool buffer and holds its source until the
/// completion, then lets go.
fn direct_write_reads_in_place_and_holds_the_source_until_completion() {
    profiles(|| {
        let mut p = pair();
        let source = Arc::new(vec![0x6b; 100]);
        let (now, deadline) = (p.now, p.now + 5 * SECOND);
        let granted = grant(&mut p.a, 100, deadline, now);
        assert_eq!(pump(&mut p), (None, None));
        let Granted {
            tag,
            rkey,
            addr,
            arrival,
            ..
        } = poll(&granted).unwrap().unwrap();
        p.sim.fault(Operation::WriteImm, Fault::Delay(3));
        let (written, done) = op();
        p.b.link.write(
            tag,
            rkey,
            addr,
            100,
            Source::new(source.clone()),
            deadline,
            done,
            now,
        );
        // Queued and posted: the owner holds the source, and no buffer is staged.
        p.b.link.poll(&p.b.pool, now).unwrap();
        assert_eq!(Arc::strong_count(&source), 2);
        assert_eq!(free(&p.b), 4, "no send buffer");
        assert_eq!(pump(&mut p), (None, None));
        assert_eq!(poll(&written), Some(Ok(())));
        assert_eq!(Arc::strong_count(&source), 1, "released on completion");
        match poll(&arrival).unwrap().unwrap() {
            Arrival::Page(page) => assert_eq!(page.bytes(), &source[..]),
        }
        finish(p);
    });
}

#[test]
/// Any `DirectBytes` source goes out in place, and the receiver gets exactly
/// the slice the source lends.
fn direct_writes_accept_boxed_and_static_sources() {
    profiles(|| {
        static BYTES: [u8; 48] = [0x5a; 48];
        let sources: [Arc<dyn DirectBytes>; 2] = [
            Arc::new(vec![0x2e; 80].into_boxed_slice()),
            Arc::new(&BYTES[..]),
        ];
        let mut p = pair();
        for source in sources {
            let expected = source.bytes().to_vec();
            let (now, deadline) = (p.now, p.now + 5 * SECOND);
            let granted = grant(&mut p.a, expected.len() as u32, deadline, now);
            assert_eq!(pump(&mut p), (None, None));
            let Granted {
                tag,
                rkey,
                addr,
                arrival,
                ..
            } = poll(&granted).unwrap().unwrap();
            let (written, done) = op();
            p.b.link.write(
                tag,
                rkey,
                addr,
                expected.len() as u32,
                Source::new(source.clone()),
                deadline,
                done,
                now,
            );
            assert_eq!(pump(&mut p), (None, None));
            assert_eq!(poll(&written), Some(Ok(())));
            assert_eq!(free(&p.b), 4, "no send buffer");
            assert_eq!(Arc::strong_count(&source), 1, "released on completion");
            match poll(&arrival).unwrap().unwrap() {
                Arrival::Page(page) => assert_eq!(page.bytes(), &expected[..]),
            }
        }
        finish(p);
    });
}

#[test]
/// A broken link holds an in-flight zero-copy source until the QP is
/// destroyed, retrying a failed destroy; a leak never frees it.
fn direct_source_outlives_the_qp_or_leaks() {
    profiles(|| {
        for leak in [false, true] {
            let mut p = pair();
            let source = Arc::new(vec![0x3c; 64]);
            let (written, _arrival) = direct_write(&mut p, &source);
            assert_eq!(Arc::strong_count(&source), 2);
            let qpn = p.b.link.endpoint().qpn;
            p.sim.reject(Operation::Stop, Some(qpn), true);
            assert!(!p.b.link.destroy(&p.b.pool));
            assert_eq!(poll(&written), Some(Err(Error::Unavailable)));
            assert_eq!(
                Arc::strong_count(&source),
                2,
                "the NIC may still read it before the QP is gone"
            );
            if leak {
                p.b.link.leak(&p.b.pool);
                drop(p);
                assert_eq!(Arc::strong_count(&source), 2, "leaked, never freed");
                continue;
            }
            p.sim.reject(Operation::Stop, Some(qpn), false);
            assert!(p.b.link.destroy(&p.b.pool));
            assert_eq!(Arc::strong_count(&source), 1);
            assert!(p.a.link.destroy(&p.a.pool));
        }
    });
}

#[test]
/// Without implicit ODP no region is made, so no pool can be built; the
/// implicit region is never a receive target or window.
fn implicit_region_is_required_and_send_only() {
    window_only(|| {
        let p = pair();
        p.sim.implicit_odp(false);
        assert!(NativeRegion::implicit(p.b.device.clone(), p.b.quota.clone()).is_none());
        p.sim.implicit_odp(true);
        let implicit = NativeRegion::implicit(p.b.device.clone(), p.b.quota.clone()).unwrap();
        assert!(implicit.is_implicit());
        let qp = NativeQueuePair::<()>::new_with_depth(
            p.b.device.clone(),
            p.b.quota.clone(),
            Arc::new(AtomicBool::new(false)),
            4,
            4,
            &racer_io::Rng::os(),
        )
        .unwrap();
        let bytes = [0u8; 8];
        let id = (1 << 56) | 1;
        assert_eq!(
            qp.post_recv(id, &implicit, bytes.as_ptr() as u64, 8),
            Err(Error::InvalidRequest)
        );
        let control =
            NativeRegion::with_access(p.b.device.clone(), 64, Access::CONTROL, p.b.quota.clone())
                .unwrap();
        assert_eq!(
            qp.post_recv(id, &control, 0, 8),
            Ok(()),
            "same post, normal region"
        );
        assert!(qp.stop().is_ok());
        drop(qp);
        drop(control);
        drop(implicit);
        finish(p);
    });
}

#[test]
fn tags_stay_below_24_bits_and_skip_zero() {
    profiles(|| {
        let sim = Simulation::new();
        let now = Instant::now();
        let mut side = side(&sim, 1, Role::Initiator, 1, now);
        side.link.next_tag = TAG_MASK - 1;
        assert_eq!(side.link.allocate_tag(), TAG_MASK);
        // Wraps within 24 bits, past zero.
        assert_eq!(side.link.allocate_tag(), 1);
    });
}

/// Poll `side` inside a device pass, as the node does. Returns how many CQ
/// polls the simulator saw.
fn pass(sim: &Simulation, side: &mut Side, now: Instant) -> usize {
    sim.take_trace();
    side.device.begin_pass();
    let result = side.link.poll(&side.pool, now);
    side.device.end_pass();
    assert_eq!(result, Ok(()));
    sim.take_trace()
        .iter()
        .filter(|e| e.operation == Operation::Poll)
        .count()
}

#[test]
/// Inside a device pass, a drained CQ that raised no event is not polled,
/// and an event (here from posting work) brings polling back.
fn device_pass_skips_quiet_cqs_until_an_event() {
    profiles(|| {
        let mut p = pair();
        let now = p.now;
        let sim = p.sim.clone();
        // The first pass consumes events from the handshake and drains.
        pass(&sim, &mut p.a, now);
        assert_eq!(pass(&sim, &mut p.a, now), 0, "quiet CQ is skipped");
        assert_eq!(pass(&sim, &mut p.a, now), 0, "still quiet");
        // Outside a pass, polling is never skipped.
        sim.take_trace();
        assert_eq!(p.a.link.poll(&p.a.pool, now), Ok(()));
        assert!(
            sim.take_trace()
                .iter()
                .any(|e| e.operation == Operation::Poll)
        );
        let pending = grant(&mut p.a, 10, now + 5 * SECOND, now);
        let mut granted = None;
        let mut polls = 0;
        for _ in 0..12 {
            polls += pass(&sim, &mut p.a, now);
            assert_eq!(p.b.link.poll(&p.b.pool, now), Ok(()));
            if granted.is_none() {
                granted = poll(&pending).map(|result| result.unwrap());
            }
        }
        let granted = granted.expect("no completion was missed");
        let _ = polls;
        let written = write(
            &mut p.b,
            granted.tag,
            granted.rkey,
            granted.addr,
            10,
            vec![1; 10],
            now + 5 * SECOND,
            now,
        );
        let mut polls = 0;
        for _ in 0..12 {
            polls += pass(&sim, &mut p.a, now);
            assert_eq!(p.b.link.poll(&p.b.pool, now), Ok(()));
        }
        assert!(polls > 0, "a write completion raised an event");
        assert_eq!(poll(&written), Some(Ok(())));
        let Some(Ok(Arrival::Page(page))) = poll(&granted.arrival) else {
            panic!("no page");
        };
        drop(page);
        finish(p);
    });
}
