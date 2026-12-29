use super::*;
use crate::liveness::{LINK_TIMEOUTS, NO_PING, RANK0_TIMEOUTS, SILENCE_TTL};

const MS: Duration = Duration::from_millis(1);

fn limits(total: usize, per_peer: usize) -> Limits {
    Limits {
        total,
        per_peer,
        recovery: Duration::from_secs(1),
    }
}

fn table(capacity: usize, total: usize, per_peer: usize) -> PeerHealth<u8> {
    PeerHealth::new(
        capacity,
        limits(total, per_peer),
        Timing {
            hang_after: Duration::from_secs(5),
            ping_timeout: Duration::from_secs(2),
        },
    )
}

/// Healthy peers are admitted up to their limit and the total; returned work leaves no record.
#[test]
fn admission_respects_peer_and_total_limits_and_leaves_no_record() {
    let t = Instant::now();
    let mut h = table(8, 3, 2);
    let a = h.acquire(&1, t).unwrap();
    let b = h.acquire(&1, t).unwrap();
    assert!(!a.probe());
    assert_eq!(h.acquire(&1, t), Err(Error::Overloaded));
    let c = h.acquire(&2, t).unwrap();
    assert_eq!(h.acquire(&3, t), Err(Error::Overloaded));
    assert_eq!(h.active(), 3);
    for (key, admit) in [(1, a), (1, b), (2, c)] {
        h.observe(&key, admit, Outcome::Verified, t);
        h.release(&key, admit, true, t);
    }
    assert_eq!(h.active(), 0);
    assert!(h.is_empty());
}

/// A failure opens the circuit for one backoff, then admits one exclusive probe.
#[test]
fn failure_backs_off_then_admits_one_probe() {
    let t = Instant::now();
    let mut h = table(8, 16, 8);
    let work = h.acquire(&1, t).unwrap();
    h.observe(&1, work, Outcome::PeerFailure, t);
    h.release(&1, work, true, t);
    assert_eq!(h.failures(&1), 1);
    assert_eq!(h.limit(&1), 4);
    let retry = t + h.backoff(&1, 1);
    assert!(h.backoff(&1, 1) >= 50 * MS && h.backoff(&1, 1) <= 100 * MS);
    assert!(!h.available(&1, retry - MS));
    assert_eq!(h.acquire(&1, retry - MS), Err(Error::Unavailable));
    assert!(h.available(&1, retry));
    let probe = h.acquire(&1, retry).unwrap();
    assert!(probe.probe());
    assert!(!h.available(&1, retry));
    assert_eq!(h.acquire(&1, retry), Err(Error::Unavailable));
    h.observe(&1, probe, Outcome::Verified, retry);
    assert!(
        h.available(&1, retry),
        "a verified probe closes the circuit at once"
    );
    h.release(&1, probe, true, retry);
    assert!(h.available(&1, retry));
    assert_eq!(h.failures(&1), 0);
}

/// A probe that fails or is abandoned after sending renews a longer backoff; one that sent
/// nothing leaves the peer eligible.
#[test]
fn failed_abandoned_and_unsent_probes() {
    let t = Instant::now();
    let mut h = table(8, 16, 8);
    h.failure(&1, t).unwrap();
    let at = t + Duration::from_secs(1);
    let probe = h.acquire(&1, at).unwrap();
    h.observe(&1, probe, Outcome::PeerFailure, at);
    h.release(&1, probe, true, at);
    assert_eq!(h.failures(&1), 2);
    assert!(!h.available(&1, at + h.backoff(&1, 2) - MS));
    let at = at + h.backoff(&1, 2);
    let probe = h.acquire(&1, at).unwrap();
    h.release(&1, probe, true, at);
    assert!(
        !h.available(&1, at),
        "an abandoned probe renews the backoff"
    );
    let at = at + h.backoff(&1, 2);
    let probe = h.acquire(&1, at).unwrap();
    h.release(&1, probe, false, at);
    assert!(
        h.available(&1, at),
        "a probe that sent nothing keeps the peer eligible"
    );
    // An answer without work closes the circuit but does not recover the limit.
    let probe = h.acquire(&1, at).unwrap();
    h.observe(&1, probe, Outcome::Answered, at);
    h.release(&1, probe, true, at);
    assert_eq!(h.failures(&1), 0);
    assert_eq!(h.limit(&1), 2);
}

/// Evidence from work admitted before a failure is ignored; neutral evidence changes nothing.
#[test]
fn stale_and_neutral_evidence_is_ignored() {
    let t = Instant::now();
    let mut h = table(8, 16, 8);
    let old = h.acquire(&1, t).unwrap();
    let failing = h.acquire(&1, t).unwrap();
    h.observe(&1, failing, Outcome::PeerFailure, t);
    h.observe(&1, failing, Outcome::PeerFailure, t);
    h.observe(&1, old, Outcome::PeerFailure, t);
    assert_eq!(h.failures(&1), 1, "one failure per generation");
    h.observe(&1, old, Outcome::Verified, t);
    assert_eq!(h.failures(&1), 1);
    h.observe(&1, old, Outcome::Neutral, t);
    h.release(&1, old, true, t);
    h.release(&1, failing, true, t);
    assert!(!h.available(&1, t));
    // Evidence for an unknown peer is dropped.
    h.observe(&9, old, Outcome::PeerFailure, t);
    assert!(!h.contains(&9));
}

/// Halved limits recover one slot per `limit` verified completions or per recovery interval.
#[test]
fn limits_halve_on_failure_and_recover() {
    let t = Instant::now();
    let mut h = table(8, 64, 8);
    h.failure(&1, t).unwrap();
    h.failure(&1, t).unwrap();
    h.failure(&1, t).unwrap();
    h.failure(&1, t).unwrap();
    assert_eq!(h.limit(&1), 1);
    h.success(&1, t);
    let verified = |h: &mut PeerHealth<u8>, at| {
        let admit = h.acquire(&1, at).unwrap();
        h.observe(&1, admit, Outcome::Verified, at);
        h.release(&1, admit, true, at);
    };
    verified(&mut h, t);
    assert_eq!(h.limit(&1), 2);
    verified(&mut h, t);
    assert_eq!(h.limit(&1), 2);
    verified(&mut h, t);
    assert_eq!(h.limit(&1), 3);
    verified(&mut h, t + Duration::from_secs(1));
    assert_eq!(h.limit(&1), 4);
    for _ in 0..64 {
        verified(&mut h, t + Duration::from_secs(2));
    }
    assert_eq!(h.limit(&1), 8);
    assert!(
        !h.contains(&1),
        "a fully recovered idle peer leaves the table"
    );
}

/// A full table evicts the oldest idle peer, and refuses new peers when every entry is busy.
#[test]
fn capacity_evicts_oldest_idle_and_refuses_when_busy() {
    let t = Instant::now();
    let mut h = table(2, 16, 8);
    h.failure(&1, t).unwrap();
    let busy = h.acquire(&2, t).unwrap();
    h.failure(&3, t).unwrap();
    assert!(!h.contains(&1) && h.contains(&2) && h.contains(&3));
    let also_busy = h.acquire(&3, t + Duration::from_secs(60)).unwrap();
    assert_eq!(h.failure(&4, t), Err(Error::Overloaded));
    assert_eq!(h.acquire(&4, t), Err(Error::Overloaded));
    assert!(!h.timed_out(&4, (), t, t + Duration::from_secs(3), 1));
    h.release(&2, busy, true, t);
    h.release(&3, also_busy, false, t);
    assert!(h.acquire(&4, t).is_ok());
    assert_eq!(h.len(), 2);
}

/// Retain keeps peers with admitted work and forgets other rejected ones.
#[test]
fn retain_keeps_admitted_work() {
    let t = Instant::now();
    let mut h = table(8, 16, 8);
    h.failure(&1, t).unwrap();
    h.failure(&2, t).unwrap();
    let admit = h.acquire(&3, t).unwrap();
    h.retain(|_| false);
    assert!(!h.contains(&1) && !h.contains(&2) && h.contains(&3));
    h.release(&3, admit, true, t);
    assert!(h.is_empty());
    assert_eq!(h.active(), 0);
}

/// Oversized backoffs never expire and never overflow; limits shrink only to one.
#[test]
fn huge_backoff_and_saturating_failures() {
    let t = Instant::now();
    let mut h = table(8, 16, 8);
    h.backoff = Backoff::new(Duration::MAX, Duration::MAX);
    h.failure(&1, t).unwrap();
    assert!(!h.available(&1, t + Duration::from_secs(1 << 40)));
    h.entries.get_mut(&1).unwrap().failures = u32::MAX;
    h.entries.get_mut(&1).unwrap().retry_at = Deadline::At(t);
    let probe = h.acquire(&1, t).unwrap();
    h.observe(&1, probe, Outcome::PeerFailure, t);
    h.release(&1, probe, true, t);
    assert_eq!(h.failures(&1), u32::MAX);
    assert_eq!(h.limit(&1), 2);
    for _ in 0..4 {
        h.failure(&1, t).unwrap();
    }
    assert_eq!(h.limit(&1), 1);
    assert!(!h.available(&1, t + Duration::from_secs(1 << 40)));
}

/// Silence lives in the same entry as the circuit: neither clears the other.
#[test]
fn silence_and_circuit_share_one_entry() {
    let t = Instant::now();
    let s = Duration::from_secs(1);
    let mut h = table(8, 16, 8);
    assert!(h.timed_out(&1, (), t, t + 2 * s, 1));
    h.failure(&1, t + 2 * s).unwrap();
    assert_eq!(h.len(), 1);
    assert_eq!(h.due_pings(t + 2 * s, 16), vec![(1, ())]);
    assert!(h.ping_result(&1, Some(false), t + 3 * s));
    h.success(&1, t + 3 * s);
    assert!(
        h.silent(&1, t + 3 * s),
        "a closed circuit does not end silence"
    );
    h.answered(&1, t + 4 * s);
    assert!(!h.silent(&1, t + 4 * s));
    assert!(h.contains(&1), "the quiet time is kept");
    for i in 0..8 {
        let at = t + 5 * s + SILENCE_TTL + i * s;
        let admit = h.acquire(&1, at).unwrap();
        h.observe(&1, admit, Outcome::Verified, at);
        h.release(&1, admit, true, at);
    }
    assert!(!h.contains(&1), "expired silence leaves the table");
    h.set_timing(h.timing());
    assert_eq!((LINK_TIMEOUTS, RANK0_TIMEOUTS, NO_PING), (2, 1, u32::MAX));
}

const S: Duration = Duration::from_secs(1);

fn silence() -> PeerHealth<u8> {
    PeerHealth::new(
        4,
        Limits::UNBOUNDED,
        Timing {
            hang_after: 5 * S,
            ping_timeout: 2 * S,
        },
    )
}

#[test]
fn a_timeout_asks_a_ping_and_only_an_unanswered_ping_makes_a_peer_silent() {
    let t = Instant::now();
    let mut s = silence();
    assert_eq!(s.timing().min_wait(), S / 2);
    assert_eq!(s.timing().hold(), 10 * S);
    assert_eq!(s.timing().ping_timeout, 2 * S);
    // A timeout is a question, not a verdict.
    assert!(s.timed_out(&1, (), t, t + 2 * S, 1));
    assert!(!s.silent(&1, t + 2 * S));
    assert_eq!(s.due_pings(t + 2 * S, 16), vec![(1, ())]);
    // One ping at a time per peer, whatever else times out meanwhile.
    assert!(!s.timed_out(&1, (), t + S, t + 3 * S, 1));
    assert!(s.due_pings(t + 3 * S, 16).is_empty());
    // The ping went unanswered: silent until it answers anything.
    assert!(s.ping_result(&1, Some(false), t + 4 * S));
    assert!(s.silent(&1, t + 4 * S));
    assert!(s.silent_peers(t + 4 * S).eq([&1]));
    assert!(!s.silent(&2, t + 4 * S));
    // A second report of the same ping changes nothing.
    assert!(!s.ping_result(&1, Some(false), t + 5 * S));
    assert!(s.silent(&1, t + 30 * S));
}

#[test]
fn a_silent_peer_is_pinged_every_hold_and_cleared_by_an_answer() {
    let t = Instant::now();
    let mut s = silence();
    assert!(s.timed_out(&1, (), t, t + 2 * S, 1));
    s.start_ping(&1, t + 2 * S);
    assert!(s.ping_result(&1, Some(false), t + 4 * S));
    // While silent, late timeouts ask nothing.
    assert!(!s.timed_out(&1, (), t + 3 * S, t + 5 * S, 1));
    assert!(s.due_pings(t + 13 * S, 16).is_empty());
    assert_eq!(s.due_pings(t + 14 * S, 16), vec![(1, ())]);
    // Still hung: silent, renewed for another hold.
    assert!(!s.ping_result(&1, Some(false), t + 16 * S));
    assert!(s.silent(&1, t + 16 * S + SILENCE_TTL));
    assert_eq!(s.due_pings(t + 26 * S, 16), vec![(1, ())]);
    // Recovered: the ping is answered.
    s.ping_result(&1, Some(true), t + 26 * S);
    assert!(!s.silent(&1, t + 26 * S));
    // Not pinged again for `quiet`, whatever times out.
    assert_eq!(s.timing().quiet(), 5 * S);
    assert!(!s.timed_out(&1, (), t + 26 * S, t + 30 * S, 1));
    assert!(s.due_pings(t + 30 * S, 16).is_empty());
    assert!(s.timed_out(&1, (), t + 26 * S, t + 31 * S, 1));
    // A silent verdict expires SILENCE_TTL after its last event.
    s.start_ping(&1, t + 31 * S);
    assert!(s.ping_result(&1, Some(false), t + 33 * S));
    assert!(!s.silent(&1, t + 34 * S + SILENCE_TTL));
}

#[test]
fn any_answer_clears_and_voids_an_outstanding_ping() {
    let t = Instant::now();
    let mut s = silence();
    // An untracked peer's answer adds no entry.
    s.answered(&9, t);
    assert!(s.is_empty());
    assert!(s.timed_out(&1, (), t, t + 2 * S, 1));
    s.start_ping(&1, t + 2 * S);
    s.answered(&1, t + 3 * S);
    // The peer answered meanwhile: a lost ping proves nothing.
    assert!(!s.ping_result(&1, Some(false), t + 4 * S));
    assert!(!s.silent(&1, t + 4 * S));
    assert!(!s.unanswered(&1, t + 4 * S));
    // Past the quiet time after the answer, a timeout asks again.
    assert!(s.timed_out(&1, (), t + 6 * S, t + 8 * S, 1));
    s.start_ping(&1, t + 8 * S);
    assert!(s.ping_result(&1, Some(false), t + 10 * S));
    // An answer clears a silent peer.
    s.answered(&1, t + 10 * S);
    assert!(!s.silent(&1, t + 10 * S));
    assert!(s.silent_peers(t + 10 * S).next().is_none());
    assert!(s.due_pings(t + 30 * S, 16).is_empty());
}

#[test]
fn a_peer_that_answered_recently_is_not_pinged_for_the_quiet_time() {
    // A busy peer answers some exchanges and leaves others (that joined
    // its running work) unanswered; an answer must not forget it.
    let t = Instant::now();
    let mut s = silence();
    assert!(s.timed_out(&1, (), t, t + 2 * S, RANK0_TIMEOUTS));
    s.start_ping(&1, t + 2 * S);
    s.ping_result(&1, Some(true), t + 3 * S);
    // It answers an exchange at 7 s: quiet until 12 s.
    s.answered(&1, t + 7 * S);
    assert!(!s.timed_out(&1, (), t + 8 * S, t + 10 * S, RANK0_TIMEOUTS));
    assert!(s.due_pings(t + 11 * S, 16).is_empty());
    // Still demoted by the unanswered exchange meanwhile.
    assert!(s.unanswered(&1, t + 11 * S));
    // A peer that hangs after its last answer is pinged once the quiet
    // time has passed, and found silent.
    assert!(s.timed_out(&1, (), t + 10 * S, t + 12 * S, RANK0_TIMEOUTS));
    s.start_ping(&1, t + 12 * S);
    assert!(s.ping_result(&1, Some(false), t + 14 * S));
    assert!(s.silent(&1, t + 14 * S));
    // An answer never shortens a quiet time already set.
    s.ping_result(&1, Some(true), t + 20 * S);
    s.answered(&1, t + 16 * S);
    assert!(!s.timed_out(&1, (), t + 22 * S, t + 24 * S, RANK0_TIMEOUTS));
    assert!(s.timed_out(&1, (), t + 23 * S, t + 25 * S, RANK0_TIMEOUTS));
}

#[test]
fn a_peer_that_shed_this_node_is_busy_for_the_quiet_time() {
    // An owner that signed `Overloaded` for this node is alive and busy: visited last until the
    // quiet time passes or it answers something else, never pinged or silent for it.
    let t = Instant::now();
    let mut s = silence();
    assert!(!s.unanswered(&1, t));
    s.shed(&1, (), t);
    assert!(s.unanswered(&1, t + S));
    assert!(!s.silent(&1, t + S));
    assert!(s.due_pings(t + S, 16).is_empty());
    assert!(s.unanswered(&1, t + 5 * S - S / 2));
    assert!(!s.unanswered(&1, t + 5 * S));
    // Another answer ends it at once.
    s.shed(&1, (), t + 10 * S);
    s.answered(&1, t + 11 * S);
    assert!(!s.unanswered(&1, t + 11 * S));
    // A ping answer does not: it is answered at once, even when busy.
    s.shed(&1, (), t + 20 * S);
    assert!(s.timed_out(&2, (), t + 18 * S, t + 21 * S, RANK0_TIMEOUTS));
    s.start_ping(&2, t + 21 * S);
    s.ping_result(&1, Some(true), t + 22 * S);
    assert!(s.unanswered(&1, t + 22 * S));
    // A shed clears a silent verdict (the peer answered) and voids an outstanding ping.
    assert!(s.ping_result(&2, Some(false), t + 23 * S));
    assert!(s.silent(&2, t + 23 * S));
    s.shed(&2, (), t + 24 * S);
    assert!(!s.silent(&2, t + 24 * S));
    assert!(s.unanswered(&2, t + 24 * S));
    assert!(!s.ping_result(&2, Some(false), t + 25 * S));
    // Bounded like any entry.
    for i in 10..20u8 {
        s.shed(&i, (), t + 30 * S);
        assert!(s.len() <= 4);
    }
}

#[test]
fn a_link_pings_after_two_timeouts_without_an_answer() {
    let t = Instant::now();
    let mut s = silence();
    assert!(!s.timed_out(&1, (), t, t + S, LINK_TIMEOUTS));
    assert!(s.due_pings(t + S, 16).is_empty());
    // Any answer in between starts the count again (and quiets it).
    s.answered(&1, t + S);
    assert!(!s.timed_out(&1, (), t + 5 * S, t + 6 * S, LINK_TIMEOUTS));
    assert!(s.timed_out(&1, (), t + 5 * S, t + 7 * S, LINK_TIMEOUTS));
    assert_eq!(s.due_pings(t + 7 * S, 16), vec![(1, ())]);
    // An answered ping also starts it again (after the quiet time).
    s.ping_result(&1, Some(true), t + 7 * S);
    assert!(!s.timed_out(&1, (), t + 12 * S, t + 13 * S, LINK_TIMEOUTS));
    assert!(s.timed_out(&1, (), t + 12 * S, t + 14 * S, LINK_TIMEOUTS));
    assert_eq!(RANK0_TIMEOUTS, 1);
}

#[test]
fn a_reader_timeout_asks_no_ping_but_marks_the_peer_unanswered() {
    let t = Instant::now();
    let mut s = silence();
    assert!(!s.unanswered(&1, t));
    assert!(!s.timed_out(&1, (), t, t + 2 * S, NO_PING));
    assert!(!s.timed_out(&1, (), t, t + 3 * S, NO_PING));
    assert!(s.due_pings(t + 3 * S, 16).is_empty());
    assert!(s.unanswered(&1, t + 3 * S));
    // A reader's timeout does not cancel a ping a link asked for.
    assert!(s.timed_out(&3, (), t, t + 2 * S, 1));
    assert!(!s.timed_out(&3, (), t, t + 2 * S, NO_PING));
    assert_eq!(s.due_pings(t + 2 * S, 16), vec![(3, ())]);
    assert!(!s.silent(&1, t + 3 * S));
    // Any answer clears it, and so does time.
    assert!(!s.unanswered(&1, t + 4 * S + SILENCE_TTL));
    s.answered(&1, t + 4 * S);
    assert!(!s.unanswered(&1, t + 4 * S));
    // An answered ping too.
    assert!(s.timed_out(&2, (), t, t + 2 * S, 1));
    s.start_ping(&2, t + 2 * S);
    assert!(s.unanswered(&2, t + 2 * S));
    s.ping_result(&2, Some(true), t + 3 * S);
    assert!(!s.unanswered(&2, t + 3 * S));
}

#[test]
fn short_exchanges_are_not_evidence_and_lost_pings_are_replaced() {
    let t = Instant::now();
    let mut s = silence();
    for i in 0..10 {
        assert!(!s.timed_out(&2, (), t + i * S, t + i * S + S / 4, 1));
    }
    assert!(s.is_empty());
    // A ping whose outcome never came back is replaced after twice its time bound.
    assert!(s.timed_out(&3, (), t, t + S, 1));
    s.start_ping(&3, t + S);
    assert!(!s.timed_out(&3, (), t, t + 4 * S, 1));
    assert!(s.timed_out(&3, (), t, t + 5 * S, 1));
}

#[test]
fn capacity_evicts_the_oldest_and_retain_drops_former_neighbors() {
    let t = Instant::now();
    let mut s = silence();
    for i in 0..10u8 {
        s.timed_out(&i, (), t, t + S + u32::from(i) * S, 1);
        assert!(s.len() <= 4);
    }
    assert_eq!(s.len(), 4);
    assert!(s.contains(&9));
    assert!(!s.contains(&0));
    assert_eq!(s.due_pings(t + 20 * S, 3), vec![(6, ()), (7, ()), (8, ())]);
    assert_eq!(s.due_pings(t + 20 * S, 3), vec![(9, ())]);
    s.retain(|n| *n % 2 == 0);
    assert!((0..10u8).all(|n| !s.contains(&n) || n % 2 == 0));
    assert!(s.contains(&8));
}
