//! Probe sequences for owners, non-owners, stale membership, version misses,
//! and budget exhaustion. Most walks are rows of [`walks`]: a configuration,
//! a budget, scripted outcomes, and the expected [`trace`].

// The attribute below also marks this file as test-only for tests/purity.rs.
#[cfg(test)]
use super::*;
use crate::read::budget::inherited_budget;
use crate::read::{ReplicaSelection, visit_order};
use std::fmt::Write;

fn config(rank: Option<usize>, owners: usize, order: VisitOrder) -> WalkConfig {
    WalkConfig {
        rank,
        owners,
        order,
        page_operation: true,
        continuation: Continuation::default(),
        handoff: 0,
        previous: 0,
        granted: 0,
        parallel_granted: false,
    }
}

/// An owner at `rank` of three, in canonical order.
fn owner(rank: usize) -> WalkConfig {
    config(Some(rank), 3, VisitOrder::canonical(3))
}

/// A reader of `owners` owners, in canonical order.
fn reader(owners: usize) -> WalkConfig {
    config(None, owners, VisitOrder::canonical(owners))
}

/// A reader that visits rank `first` first.
fn first(first: usize) -> WalkConfig {
    config(
        None,
        3,
        visit_order(ReplicaSelection::Spread, 3, |r| r == first, |_| 0),
    )
}

/// A reader that visits ranks 1, 2, 0.
fn order_120() -> VisitOrder {
    visit_order(ReplicaSelection::Spread, 3, |r| r != 0, |r| 3 - r as u64)
}

fn budget(attempts: u32) -> AcquisitionBudget {
    AcquisitionBudget::new(Instant::now() + Duration::from_secs(60), attempts)
}

/// Drive a walk with scripted outcomes; return probes, the request budget's
/// attempts and the pending handoff and granted flags, and the end.
fn drive(
    walk: &mut CandidateWalk,
    budget: &mut AcquisitionBudget,
    mut outcome: impl FnMut(&Probe, &mut AcquisitionBudget) -> Outcome,
) -> (Vec<(Probe, u32, String)>, End) {
    let mut probes = Vec::new();
    loop {
        match walk.next(budget).unwrap() {
            Step::Probe(probe) => {
                let p = walk.pending.as_ref().unwrap();
                let flags = format!(
                    "{}{}",
                    if p.handoff { "h" } else { "" },
                    if p.granted { "g" } else { "" }
                );
                let request = walk.request_budget(budget);
                let a = request.remaining_attempts();
                probes.push((probe, a, format!("{flags}:{a}")));
                let result = outcome(&probe, request);
                if let Some(end) = walk.complete(budget, result).unwrap() {
                    return (probes, end);
                }
            }
            Step::Granted(batch) => {
                let mut copy = false;
                for probe in batch {
                    let mut grant = granted_budget(budget.deadline());
                    let a = grant.remaining_attempts();
                    probes.push((probe, a, format!("hg:{a}")));
                    copy |= outcome(&probe, &mut grant) == Outcome::Copy;
                }
                if let Some(end) = walk.complete_granted(copy) {
                    return (probes, end);
                }
            }
            Step::End(end) => return (probes, end),
        }
    }
}

/// Plan `probe`'s exchange on `request` with a one second attempt timeout.
fn plan(request: &mut AcquisitionBudget, deadline: Instant, probe: &Probe) -> Result<AttemptPlan> {
    plan_attempt(
        request,
        AttemptInputs {
            now: Instant::now(),
            caller_deadline: deadline,
            remaining_opportunities: probe.remaining_opportunities,
            route: probe.route,
            mode: probe.mode,
            attempt_timeout: Duration::from_secs(1),
        },
    )
}

fn charge(walk: &mut CandidateWalk, b: &mut AcquisitionBudget, probe: &Probe) -> AttemptPlan {
    let deadline = b.deadline();
    plan(walk.request_budget(b), deadline, probe).unwrap()
}

/// What a scripted probe spends of its request budget before it answers.
#[derive(Clone, Copy)]
enum Spend {
    Nothing,
    /// Every attempt, as a forwarded funded route does.
    All,
    One,
}

const COPY: Outcome = Outcome::Copy;
const MISS: Outcome = Outcome::Probe(ProbeOutcome::CopyMiss);
const VU: Outcome = Outcome::Probe(ProbeOutcome::VersionUnavailable);
const OVL: Outcome = Outcome::Probe(ProbeOutcome::Overloaded);
const UNR: Outcome = Outcome::Probe(ProbeOutcome::Unreachable);
const T_UNR: Outcome = Outcome::Transport(ProbeOutcome::Unreachable);
const T_OVL: Outcome = Outcome::Transport(ProbeOutcome::Overloaded);
const SHED: Outcome = Outcome::Shed;
const FETCHING: Outcome = Outcome::Fetching;
const TIMEOUT: Outcome = Outcome::TimedOut;
const FAILED: Outcome = Outcome::Failed;
const STALE: Outcome = Outcome::StaleMembership;
const BEHIND: Outcome = Outcome::StaleDestination;

/// Walk `cfg` on `b`; each probe answers `script[canonical]` (the last entry
/// for later ranks; no entry: no probe expected). The trace lists each probe
/// as `{canonical}{A|C}{opportunities}{F|S|D}{p}` with its request budget,
/// then the end, the walk's budget after, and `r0` when rank 0 left an owner
/// unanswered.
fn trace(cfg: WalkConfig, mut b: AcquisitionBudget, spend: Spend, script: &[Outcome]) -> String {
    let mut walk = CandidateWalk::new(cfg);
    let (probes, end) = drive(&mut walk, &mut b, |p, request| {
        match spend {
            Spend::Nothing => {}
            Spend::All => drop(request.partition(request.remaining_attempts()).unwrap()),
            Spend::One => drop(request.partition(1).unwrap()),
        }
        *script
            .get(p.canonical)
            .or(script.last())
            .expect("no probe expected")
    });
    let mut s = String::new();
    for (p, _, budget) in &probes {
        let mode = if p.mode == Mode::Acquire { 'A' } else { 'C' };
        let route = match p.route {
            RouteMode::FundedRoute => 'F',
            RouteMode::SharedRoute => 'S',
        };
        let previous = if p.previous { "p" } else { "" };
        let (c, o) = (p.canonical, p.remaining_opportunities);
        write!(s, "{c}{mode}{o}{route}{previous}{budget} ").unwrap();
    }
    let r0 = if walk.rank0_unanswered { " r0" } else { "" };
    let a = b.remaining_attempts();
    write!(s, "=> {end:?} {a}{r0}").unwrap();
    s
}

#[test]
fn walks() {
    let with = |cfg: WalkConfig, f: &dyn Fn(&mut WalkConfig)| {
        let mut cfg = cfg;
        f(&mut cfg);
        cfg
    };
    let nothing = Spend::Nothing;
    #[rustfmt::skip]
    #[allow(clippy::type_complexity)]
    let rows: Vec<(&str, WalkConfig, AcquisitionBudget, Spend, &[Outcome], &str)> = vec![
        // An owner asks rank 0 to acquire, the rest copy-only, then gets origin. The Acquire
        // carries exactly the exchange and one origin credit.
        ("owner", owner(2), budget(32), nothing, &[MISS], "0A3F:2 1C2S:32 => Origin { rank: 2, evidence: [CopyMiss, CopyMiss] } 32"),
        ("rank 0 owner: origin at once", owner(0), budget(1), nothing, &[], "=> Origin { rank: 0, evidence: [] } 1"),
        // An owner delegates only with credit left for its own origin: rank 1 needs three, rank 2
        // four (the Acquire, rank 1's probe, and its origin).
        ("rank 1, 2 credits", owner(1), budget(2), nothing, &[MISS], "0C2S:2 => Origin { rank: 1, evidence: [CopyMiss] } 2"),
        ("rank 1, 3 credits", owner(1), budget(3), nothing, &[MISS], "0A2F:2 => Origin { rank: 1, evidence: [CopyMiss] } 3"),
        ("rank 2, 3 credits", owner(2), budget(3), nothing, &[MISS], "0C3S:3 1C2S:3 => Origin { rank: 2, evidence: [CopyMiss, CopyMiss] } 3"),
        ("rank 2, 4 credits", owner(2), budget(4), nothing, &[MISS], "0A3F:2 1C2S:4 => Origin { rank: 2, evidence: [CopyMiss, CopyMiss] } 4"),
        // A non-owner visiting 1, 2, 0 funds rank 1 fully while rank 2's minimum still fits.
        ("reader slack", config(None, 3, order_120()), budget(8), Spend::All, &[MISS], "1A3F:4 2A2F:4 0A1S:0 => Exhausted { funding: false } 0"),
        // A delegated version miss ends without origin; a copy-only one is only evidence.
        ("delegated version miss", owner(2), budget(8), nothing, &[VU], "0A3F:2 => VersionUnavailable 8"),
        ("copy-only version miss", owner(2), budget(8), nothing, &[MISS, VU], "0A3F:2 1C2S:8 => Origin { rank: 2, evidence: [CopyMiss, VersionUnavailable] } 8"),
        ("metadata never delegates", with(owner(1), &|c| c.page_operation = false), budget(8), nothing, &[MISS], "0C2S:8 => Origin { rank: 1, evidence: [CopyMiss] } 8"),
        // Handoff targets: copy-only after predecessors, never predecessor evidence; a stale one
        // is only a miss; a copy wins; non-page walks ignore them.
        ("handoff", with(owner(1), &|c| c.handoff = 2), budget(8), nothing, &[OVL, MISS], "0A4F:5 3C3Sh:8 4C2Sh:8 => Exhausted { funding: false } 8 r0"),
        ("stale handoff", with(owner(0), &|c| c.handoff = 1), budget(8), nothing, &[STALE], "3C2Sh:8 => Origin { rank: 0, evidence: [] } 8"),
        ("handoff copy", with(owner(0), &|c| c.handoff = 3), budget(8), nothing, &[MISS, MISS, MISS, MISS, COPY], "3C4Sh:8 4C3Sh:8 => Copy 8"),
        ("metadata handoff", with(owner(0), &|c| { c.handoff = 3; c.page_operation = false; }), budget(8), nothing, &[], "=> Origin { rank: 0, evidence: [] } 8"),
        // Handoff probes never spend the origin credit, nor go out without links.
        ("handoff, 3 credits", with(owner(0), &|c| c.handoff = 3), budget(3), Spend::One, &[MISS], "3C4Sh:3 4C3Sh:2 => Origin { rank: 0, evidence: [] } 1"),
        ("handoff, 1 credit", with(owner(0), &|c| c.handoff = 3), budget(1), nothing, &[], "=> Origin { rank: 0, evidence: [] } 1"),
        // A stale handoff target is a miss, never walk evidence.
        ("behind handoff", with(owner(1), &|c| c.handoff = 1), budget(8), nothing, &[MISS, MISS, MISS, BEHIND], "0A3F:5 3C2Sh:8 => Origin { rank: 1, evidence: [CopyMiss] } 8"),
        // Tight links: the first probe of rank 0 (Acquire or copy-only) gets a full failure route
        // and leaves one link for rank 1; the last predecessor may use the whole pool. Without a
        // failure route the first route is capped at four links.
        // A non-owner funds an out-of-order owner (8 links), at least its minimum.
        ("out of order", first(1), budget(32), nothing, &[VU], "1A3F:4 0A2S:32 2A1S:32 => VersionUnavailable 32"),
        ("out of order, minimum", first(1), budget(3), nothing, &[VU], "1A3F:3 0A2S:3 2A1S:3 => VersionUnavailable 3"),
        // Transient evidence exhausts a reader and notes a route failure.
        ("transient", reader(2), budget(32), nothing, &[T_UNR, VU], "0A2S:32 1A1S:32 => Exhausted { funding: false } 32"),
        ("last attempt is copy-only", reader(1), budget(1), nothing, &[COPY], "0C1S:1 => Copy 1"),
        // A bounded route that cannot be funded stops with the funding site.
        ("unfundable bounded", with(reader(3), &|c| c.continuation.bounded_routes = true), budget(2), nothing, &[MISS], "0A3F:2 => Exhausted { funding: true } 2"),
        // `StaleMembership` ends the epoch and returns the child's credits.
        ("stale membership", first(2), budget(32), nothing, &[STALE], "2A3F:5 => StaleMembership 32"),
        // A destination that is behind is skipped, without a route failure.
        ("behind, next owner", reader(3), budget(32), nothing, &[BEHIND, COPY], "0A3S:32 1A2S:32 => Copy 32"),
        ("behind everywhere", reader(2), budget(32), nothing, &[BEHIND], "0A2S:32 1A1S:32 => Exhausted { funding: false } 32"),
        // An owner keeps its authority, with transient evidence.
        ("owner behind", config(Some(1), 2, VisitOrder::canonical(2)), budget(32), nothing, &[BEHIND], "0A2F:2 => Origin { rank: 1, evidence: [Unreachable] } 32"),
        // Predecessors that held the same rank under the previous membership are asked under it;
        // handoff targets never are; a copy from one wins; readers and metadata ignore the bits.
        ("previous", with(owner(2), &|c| { c.previous = 0b01; c.handoff = 1; }), budget(8), nothing, &[OVL, MISS], "0A4Fp:5 1C3S:8 3C2Sh:8 => Exhausted { funding: false } 8 r0"),
        ("previous copy", with(owner(1), &|c| c.previous = 0b01), budget(8), nothing, &[COPY], "0A2Fp:2 => Copy 8"),
        ("previous, reader", with(reader(3), &|c| c.previous = 0b111), budget(8), nothing, &[MISS], "0A3S:8 1A2S:8 2A1S:8 => Exhausted { funding: false } 8"),
        ("previous, metadata", with(owner(1), &|c| { c.previous = 0b01; c.page_operation = false; }), budget(8), nothing, &[MISS], "0C2S:8 => Origin { rank: 1, evidence: [CopyMiss] } 8"),
        // A stale answer under the previous membership is transient evidence, never a refresh.
        ("previous stale", with(owner(2), &|c| c.previous = 0b11), budget(8), nothing, &[STALE, MISS], "0A3Fp:2 1C2Sp:8 => Origin { rank: 2, evidence: [Unreachable, CopyMiss] } 8"),
        ("previous behind", with(owner(2), &|c| c.previous = 0b11), budget(8), nothing, &[BEHIND, MISS], "0A3Fp:2 1C2Sp:8 => Origin { rank: 2, evidence: [Unreachable, CopyMiss] } 8"),
        // A destination's own shed, a transport `Overloaded` and an unsigned overload (a holder
        ("first 0", first(0), budget(8), nothing, &[MISS], "0A3S:8 1A2S:8 2A1S:8 => Exhausted { funding: false } 8"),
        ("first 1", first(1), budget(8), nothing, &[MISS], "1A3F:4 0A2S:8 2A1S:8 => Exhausted { funding: false } 8"),
        ("first 2", first(2), budget(8), nothing, &[MISS], "2A3F:5 0A2S:8 1A1S:8 => Exhausted { funding: false } 8"),
        // A small budget visits rank 0 first instead of failing to fund rank 2.
        ("small budget", first(2), budget(3), nothing, &[COPY, MISS], "0A3S:3 => Copy 3"),
        // An owner whose probe of rank 0 (delegated or copy-only) is unanswered leaves the fetch to
        // rank 0; a later predecessor's copy still wins.
        ("rank 0 silent", owner(1), budget(8), nothing, &[TIMEOUT], "0A2F:2 => Exhausted { funding: false } 8 r0"),
        ("rank 0 silent, copy-only", owner(1), budget(2), nothing, &[TIMEOUT], "0C2S:2 => Exhausted { funding: false } 2 r0"),
        ("rank 0 silent, copy", owner(2), budget(8), nothing, &[TIMEOUT, COPY], "0A3F:2 1C2S:8 => Copy 8 r0"),
        ("rank 0 silent, miss", owner(2), budget(8), nothing, &[TIMEOUT, MISS], "0A3F:2 1C2S:8 => Exhausted { funding: false } 8 r0"),
        // Only an owner's probe of rank 0 timing out withholds origin.
        ("rank 0 unreachable", owner(1), budget(8), nothing, &[T_UNR], "0A2F:2 => Origin { rank: 1, evidence: [Unreachable] } 8"),
        ("rank 0 overloaded", owner(1), budget(8), nothing, &[OVL], "0A2F:2 => Exhausted { funding: false } 8 r0"),
        ("rank 0 miss", owner(1), budget(8), nothing, &[MISS], "0A2F:2 => Origin { rank: 1, evidence: [CopyMiss] } 8"),
        ("rank 0 shed", owner(1), budget(8), nothing, &[SHED], "0A2F:2 => Origin { rank: 1, evidence: [Overloaded] } 8"),
        // Rank 0's flight is full: proof it is fetching, so origin is left to it; a later
        // predecessor's copy still wins, and other owners' full flights are a shed.
        ("rank 0 fetching", owner(1), budget(8), nothing, &[FETCHING], "0A2F:2 => Exhausted { funding: false } 8 r0"),
        ("rank 0 fetching, copy", owner(2), budget(8), nothing, &[FETCHING, COPY], "0A3F:2 1C2S:8 => Copy 8 r0"),
        ("rank 1 fetching", owner(2), budget(8), nothing, &[MISS, FETCHING], "0A3F:2 1C2S:8 => Origin { rank: 2, evidence: [CopyMiss, Overloaded] } 8"),
        ("reader, rank 0 fetching", reader(3), budget(8), nothing, &[FETCHING], "0A3S:8 1A2S:8 2A1S:8 => Exhausted { funding: false } 8"),
        ("rank 1 silent", owner(2), budget(8), nothing, &[MISS, TIMEOUT], "0A3F:2 1C2S:8 => Origin { rank: 2, evidence: [CopyMiss, Unreachable] } 8"),
        ("metadata silent", with(owner(1), &|c| c.page_operation = false), budget(8), nothing, &[TIMEOUT], "0C2S:8 => Origin { rank: 1, evidence: [Unreachable] } 8"),
        ("handoff silent", with(owner(0), &|c| c.handoff = 1), budget(8), nothing, &[TIMEOUT], "3C2Sh:8 => Origin { rank: 0, evidence: [] } 8"),
        // For a reader a timeout is `Transport(Unreachable)` (same trace).
        ("reader silent", reader(2), budget(32), nothing, &[TIMEOUT], "0A2S:32 1A1S:32 => Exhausted { funding: false } 32"),
        ("reader unreachable", reader(2), budget(32), nothing, &[T_UNR], "0A2S:32 1A1S:32 => Exhausted { funding: false } 32"),
        // Readers and rank 0 never withhold origin for a timeout.
        ("reader, unknown", reader(3), budget(8), nothing, &[TIMEOUT], "0A3S:8 1A2S:8 2A1S:8 => Exhausted { funding: false } 8"),
        ("rank 0, unknown", owner(0), budget(8), nothing, &[TIMEOUT], "=> Origin { rank: 0, evidence: [] } 8"),
        // Granted handoff targets: on their own grant, before a delegated rank 0's origin; an
        // unreachable one is a miss without a route failure; a copy ends the walk; the walk's
        // budget never grows.
        ("successor", with(owner(0), &|c| { c.handoff = 2; c.granted = 1; }), budget(1), nothing, &[MISS], "3C7Fhg:1 => Origin { rank: 0, evidence: [] } 1"),
        ("successor copy", with(owner(0), &|c| { c.handoff = 1; c.granted = 1; }), budget(1), nothing, &[COPY], "3C6Fhg:1 => Copy 1"),
        ("successor unreachable", with(owner(0), &|c| { c.handoff = 2; c.granted = 2; }), budget(1), nothing, &[STALE, STALE, STALE, T_UNR, STALE], "3C7Fhg:1 4C6Fhg:1 => Origin { rank: 0, evidence: [] } 1"),
        ("successor after delegation", with(owner(1), &|c| { c.handoff = 1; c.granted = 1; }), budget(3), nothing, &[UNR, MISS], "0A3F:2 3C6Fhg:1 => Origin { rank: 1, evidence: [Unreachable] } 3"),
        ("reader, no successors", with(reader(3), &|c| c.granted = 1), budget(32), nothing, &[MISS], "0A3S:32 1A2S:32 2A1S:32 => Exhausted { funding: false } 32"),
        // Granted targets of a delegated rank 0 keep the origin credit.
        ("granted lineage", with(owner(0), &|c| { c.handoff = 3; c.granted = 2; }), budget(1), nothing, &[MISS], "3C8Fhg:1 4C7Fhg:1 => Origin { rank: 0, evidence: [] } 1"),
        ("granted lineage copy", with(owner(0), &|c| { c.handoff = 3; c.granted = 2; }), budget(1), nothing, &[MISS, MISS, MISS, MISS, COPY], "3C8Fhg:1 4C7Fhg:1 => Copy 1"),
        // Granted targets timing out never withhold origin; rank 0's timeout still does.
        ("granted silent", with(owner(1), &|c| { c.handoff = 2; c.granted = 2; }), budget(8), nothing, &[MISS, TIMEOUT], "0A4F:5 3C7Fhg:1 4C6Fhg:1 => Origin { rank: 1, evidence: [CopyMiss] } 8"),
        ("granted, rank 0 silent", with(owner(1), &|c| { c.handoff = 2; c.granted = 2; }), budget(8), nothing, &[TIMEOUT, MISS], "0A4F:5 3C7Fhg:1 4C6Fhg:1 => Exhausted { funding: false } 8 r0"),
        // A transport `Overloaded` on an owner's route to rank 0 withholds origin like a timeout;
        // a reader's never does.
        ("transport overload, rank 1", owner(1), budget(owner_funding_min(1)), nothing, &[OVL, MISS], "0A2F:2 => Exhausted { funding: false } 3 r0"),
        ("transport overload, rank 2", owner(2), budget(owner_funding_min(2)), nothing, &[OVL, MISS], "0A3F:2 1C2S:4 => Exhausted { funding: false } 4 r0"),
        ("transport overload, reader", reader(3), budget(8), nothing, &[OVL], "0A3S:8 1A2S:8 2A1S:8 => Exhausted { funding: false } 8"),
        // Rank 0 answering that its own acquisition failed is `Probe(Unreachable)`: this owner
        // may fetch.
        ("rank 2 failed", owner(2), budget(8), nothing, &[FAILED, MISS], "0A3F:2 1C2S:8 => Origin { rank: 2, evidence: [Unreachable, CopyMiss] } 8"),
        ("rank 0 failed", owner(1), budget(8), nothing, &[FAILED], "0A2F:2 => Origin { rank: 1, evidence: [Unreachable] } 8"),
        // Rank 2 with inherited credits: rank 0 behind, rank 1 misses; the origin credit is left.
        ("inherited owner", owner(2), { let deadline = Instant::now() + Duration::from_secs(60); inherited_budget(deadline, deadline, 3).unwrap() }, nothing, &[BEHIND, MISS], "0C3S:3 1C2S:3 => Origin { rank: 2, evidence: [Unreachable, CopyMiss] } 3"),
    ];
    let mut wrong = String::new();
    for (name, cfg, b, spend, script, expected) in rows {
        let actual = trace(cfg, b, spend, script);
        if actual != expected {
            writeln!(wrong, "        // {name}\n        \"{actual}\",").unwrap();
        }
    }
    assert!(wrong.is_empty(), "\n{wrong}");
}

#[test]
fn pure_rules() {
    // Owner funding: rank 0 the exchange and its origin; rank r > 0 the exchange, an Acquire to
    // rank 0 (two), r - 1 copy-only probes and its origin; without delegation one copy-only probe
    // per predecessor.
    assert_eq!(
        [owner_funding(0), owner_funding(1), owner_funding(2)],
        [2, 4, 5]
    );
    assert_eq!(
        [
            owner_funding_min(0),
            owner_funding_min(1),
            owner_funding_min(2)
        ],
        [2, 3, 4]
    );
    assert_eq!(order_120().ranks().collect::<Vec<_>>(), [1, 2, 0]);
    assert_eq!(first(1).order.get(0), Some(1));
    assert_eq!(first(2).order.get(0), Some(2));
    // Handoff targets skip this node, its predecessors and unchanged sets.
    assert!(handoff_targets(&[1, 2, 3], &[2, 1, 3], 0).is_empty());
    assert_eq!(
        handoff_targets(&[1, 2, 3], &[9, 1, 2], 0).as_slice(),
        [1, 2, 3]
    );
    assert_eq!(
        handoff_targets(&[1, 2, 3], &[9, 1, 2], 1).as_slice(),
        [2, 3]
    );
    assert_eq!(handoff_targets(&[1, 2, 3], &[2, 3, 4], 2).as_slice(), [1]);
    assert!(handoff_targets(&[1], &[1, 2], 1).is_empty());
    assert!(handoff_targets::<i32>(&[], &[1], 0).is_empty());
    // Predecessors that held the same rank.
    for (previous, current, rank, bits) in [
        (&[1, 2, 3][..], &[1, 2, 3][..], 2, 0b11),
        (&[1, 2, 3], &[1, 2, 3], 0, 0),
        (&[1, 2, 3], &[9, 1, 2], 2, 0),
        (&[1, 2, 3], &[1, 3, 4], 2, 0b01),
        (&[1], &[1, 2, 3], 2, 0b01),
        (&[], &[1, 2], 1, 0),
    ] {
        assert_eq!(same_rank_previous(previous, current, rank), bits);
    }
    // Each epoch refreshes at most once, and only to a strictly newer membership.
    for (retried, previous, latest, action) in [
        (true, 1, Some(2), Ok(StaleAction::Skip)),
        (false, 2, Some(2), Ok(StaleAction::Skip)),
        (false, 3, Some(2), Ok(StaleAction::Skip)),
        (false, 2, None, Err(Error::Unavailable)),
        (false, 2, Some(3), Ok(StaleAction::Refresh)),
    ] {
        assert_eq!(stale_action(retried, previous, latest), action);
    }
    // A reader falls back once, with a recent previous membership that lists it.
    for (owner, retried, recent, fallback) in [
        (false, false, true, true),
        (false, true, true, false),
        (false, false, false, false),
        (true, false, true, false),
    ] {
        assert_eq!(previous_fallback(owner, retried, recent), fallback);
    }
    // A reader that cannot fall back waits a third of what is left, within bounds, twice; a
    // second wait must be affordable. Two waits cover the 5 s propagation window of a 10 s read.
    let (secs, ms) = (Duration::from_secs, Duration::from_millis);
    for (waits, affordable, remaining, wait) in [
        (0, true, secs(9), Some(secs(3))),
        (0, false, secs(9), Some(secs(3))),
        (2, true, secs(5), None),
        (0, true, secs(60), Some(MAX_STALE_WAIT)),
        (0, true, ms(900), Some(ms(300))),
        (MAX_STALE_WAITS, true, secs(9), None),
        (1, false, secs(9), None),
        (0, true, ms(749), None),
        (0, false, Duration::ZERO, None),
        (0, true, ms(750), Some(MIN_STALE_WAIT)),
    ] {
        assert_eq!(
            stale_wait(waits, affordable, remaining),
            wait,
            "{waits} {remaining:?}"
        );
    }
    let first_wait = stale_wait(0, true, secs(10)).unwrap();
    let second = stale_wait(1, true, secs(10) - first_wait).unwrap();
    assert!(first_wait + second >= ms(5500));
    // A local hop budget shortfall is evidence, not terminal.
    for (error, outcome) in [
        (Error::Os(1), Some(ProbeOutcome::Unreachable)),
        (Error::Overloaded, Some(ProbeOutcome::Overloaded)),
        (Error::Unauthorized, Some(ProbeOutcome::UnusableCopy)),
        (Error::Internal, Some(ProbeOutcome::UnusableCopy)),
        (Error::CorruptRecord, Some(ProbeOutcome::UnusableCopy)),
        (Error::MissingKey, Some(ProbeOutcome::UnusableCopy)),
        (Error::InvalidRequest, Some(ProbeOutcome::UnusableCopy)),
        (Error::DeadlineExceeded, None),
        (Error::Canceled, None),
        (Error::OriginRejected, None),
        (Error::OriginForbidden, None),
        (Error::HopBudgetExhausted, Some(ProbeOutcome::Unreachable)),
    ] {
        assert_eq!(transport_outcome(error), outcome);
    }
    // A shared share is short only below an owner's minimum.
    for (attempts, canonical, visits, short) in [
        (2, 0, 3, false),
        (4, 1, 2, false),
        (3, 1, 2, true),
        (4, 2, 1, false),
        (3, 2, 1, true),
    ] {
        assert_eq!(
            shared_share_short(&budget(attempts), canonical, visits),
            short
        );
    }
}

#[test]
fn remaining_walk() {
    // (rank, owners, outcomes, probes `(canonical, opportunities)`, end)
    for (rank, owners, outcomes, probes, end) in [
        (
            0,
            3,
            &[T_OVL, MISS][..],
            &[(1, 2), (2, 1)][..],
            RemainingEnd::Unavailable,
        ),
        (1, 3, &[VU], &[(2, 1)], RemainingEnd::None),
        (0, 2, &[COPY], &[(1, 1)], RemainingEnd::Copy),
        (2, 3, &[], &[], RemainingEnd::None),
        (0, 2, &[BEHIND], &[(1, 1)], RemainingEnd::Unavailable),
        (0, 2, &[TIMEOUT], &[(1, 1)], RemainingEnd::Unavailable),
        (0, 2, &[FAILED], &[(1, 1)], RemainingEnd::Unavailable),
    ] {
        let mut walk = RemainingWalk::new(rank, owners);
        let mut seen = Vec::new();
        let mut last = None;
        for outcome in outcomes {
            let p = walk.next_probe().unwrap();
            assert_eq!(p.mode, Mode::CopyOnly);
            seen.push((p.canonical, p.remaining_opportunities));
            last = walk.complete(*outcome);
        }
        assert_eq!(seen, probes);
        assert_eq!(last.unwrap_or_else(|| walk.next_probe().unwrap_err()), end);
    }
}

#[test]
fn attempt_plan_shares_deadline_and_reserves_credits() {
    let now = Instant::now();
    let deadline = now + Duration::from_secs(12);
    let mut b = AcquisitionBudget::new(deadline, 9);
    let inputs = AttemptInputs {
        now,
        caller_deadline: deadline,
        remaining_opportunities: 3,
        route: RouteMode::SharedRoute,
        mode: Mode::Acquire,
        attempt_timeout: Duration::from_secs(60),
    };
    let plan = plan_attempt(&mut b, inputs).unwrap();
    assert_eq!(plan.overall, deadline);
    assert_eq!(plan.share, now + Duration::from_secs(4));
    assert_eq!(plan.attempt_end, deadline);
    // 8 attempts after the sender's, ceil(8 / 3) = 3 forwarded.
    assert_eq!(plan.remote_attempts, 3);
    assert_eq!(b.remaining_attempts(), 5);
    // Reserve min(share, (overall - share) / 2) = 4s for fallback.
    assert_eq!(plan.complete_by, deadline - Duration::from_secs(4));
    assert_eq!(plan.observation, Duration::from_secs(4));
    let funded = AttemptInputs {
        route: RouteMode::FundedRoute,
        ..inputs
    };
    assert_eq!(plan_attempt(&mut b, funded).unwrap().remote_attempts, 4);
    assert_eq!(b.remaining_attempts(), 0);
    let mut empty = AcquisitionBudget::new(deadline, 0);
    assert_eq!(plan_attempt(&mut empty, inputs), Err(Error::Unavailable));
    let mut late = AcquisitionBudget::new(now, 1);
    assert_eq!(
        plan_attempt(&mut late, inputs),
        Err(Error::DeadlineExceeded)
    );
}

#[test]
fn abandon_returns_credits() {
    let mut walk = CandidateWalk::new(first(2));
    let mut b = budget(32);
    assert!(matches!(walk.next(&mut b).unwrap(), Step::Probe(_)));
    assert_eq!(b.remaining_attempts(), 32 - owner_funding(2));
    walk.abandon(&mut b).unwrap();
    assert_eq!(b.remaining_attempts(), 32);
    let mut walk = CandidateWalk::new(WalkConfig {
        handoff: 1,
        granted: 1,
        ..owner(0)
    });
    let mut b = budget(2);
    let Step::Probe(probe) = walk.next(&mut b).unwrap() else {
        panic!("expected a successor probe");
    };
    assert!(
        walk.pending
            .as_ref()
            .is_some_and(|p| p.granted && p.handoff)
    );
    assert_eq!(probe.canonical, 3);
    walk.abandon(&mut b).unwrap();
    assert_eq!(b.remaining_attempts(), 2);
}

#[test]
fn retry_pending_plans_the_same_destination_again() {
    let mut walk = CandidateWalk::new(config(None, 3, order_120()));
    let mut b = budget(8);
    let Step::Probe(first) = walk.next(&mut b).unwrap() else {
        panic!("expected a probe");
    };
    assert_eq!(first.canonical, 1);
    let deadline = Instant::now() + Duration::from_secs(30);
    let sent = plan(walk.request_budget(&mut b), deadline, &first)
        .unwrap()
        .remote_attempts;
    assert_eq!(sent, owner_funding(1) - 1);
    // The destination was behind: its credits come back, the exchange not.
    walk.request_budget(&mut b).refund_remote(sent).unwrap();
    walk.retry_pending(&mut b).unwrap();
    assert_eq!(b.remaining_attempts(), 7);
    let Step::Probe(again) = walk.next(&mut b).unwrap() else {
        panic!("expected a probe");
    };
    assert_eq!(
        (again.index, again.canonical),
        (first.index, first.canonical)
    );
    assert_eq!(
        walk.request_budget(&mut b).remaining_attempts(),
        owner_funding_min(1)
    );
    walk.complete(&mut b, BEHIND).unwrap();
    let Step::Probe(next) = walk.next(&mut b).unwrap() else {
        panic!("expected a probe");
    };
    assert_eq!(next.canonical, 2);
}

#[test]
fn granted_and_handoff_probes_neither_grow_the_budget_nor_withhold_origin() {
    let mut walk = CandidateWalk::new(WalkConfig {
        handoff: 2,
        granted: 1,
        ..owner(0)
    });
    let mut b = budget(4);
    let start = b.remaining_attempts();
    let mut probes = Vec::new();
    let end = loop {
        match walk.next(&mut b).unwrap() {
            Step::Granted(_) => unreachable!("grants are sequential here"),
            Step::Probe(probe) => {
                probes.push(probe.canonical);
                let successor = walk.pending.as_ref().is_some_and(|p| p.granted);
                let request = walk.request_budget(&mut b);
                let outcome = if successor {
                    let sent = request.send_remote(1).unwrap();
                    request.refund_remote(sent).unwrap();
                    BEHIND
                } else {
                    TIMEOUT
                };
                if let Some(end) = walk.complete(&mut b, outcome).unwrap() {
                    break end;
                }
                let now = b.remaining_attempts();
                assert!(now <= start, "{now} > {start}");
            }
            Step::End(end) => break end,
        }
    };
    assert_eq!(probes, [3, 4]);
    assert!(matches!(end, End::Origin { rank: 0, .. }), "{end:?}");
    assert!(!walk.rank0_unanswered);
}

/// Granted probes go out at once, each on its own grant and one shared time share; misses leave
/// the walk exactly as the sequential walk leaves it, and any copy ends it.
#[test]
fn parallel_granted_probes_go_out_at_once_and_match_the_sequential_walk() {
    for rank in [0, 1, 2] {
        for granted in 1..=MAX_TARGETS - 1 {
            let cfg = WalkConfig {
                handoff: granted + 1,
                granted,
                ..owner(rank)
            };
            let script =
                |p: &Probe, _: &mut AcquisitionBudget| if p.canonical < 3 { T_UNR } else { MISS };
            let run = |parallel_granted| {
                let mut walk = CandidateWalk::new(WalkConfig {
                    parallel_granted,
                    ..cfg
                });
                let mut b = budget(8);
                let (probes, end) = drive(&mut walk, &mut b, script);
                let canonical: Vec<_> = probes.iter().map(|(p, ..)| p.canonical).collect();
                (end, canonical, b.remaining_attempts(), probes)
            };
            let (seq, par) = (run(false), run(true));
            let comparable = |probes: &[(Probe, u32, String)]| {
                probes
                    .iter()
                    .map(|(p, a, flags)| {
                        (
                            p.index,
                            p.canonical,
                            p.mode,
                            p.route,
                            p.previous,
                            *a,
                            flags.clone(),
                        )
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                (&seq.0, &seq.1, seq.2, comparable(&seq.3)),
                (&par.0, &par.1, par.2, comparable(&par.3)),
                "rank {rank}, {granted} granted"
            );
            // The batch shares the first granted probe's time share; each has the grant's credits.
            let batch: Vec<_> = par
                .3
                .iter()
                .filter(|(p, ..)| p.canonical >= 3)
                .take(granted)
                .collect();
            assert!(batch.iter().all(|(p, a, _)| {
                p.remaining_opportunities == batch[0].0.remaining_opportunities
                    && p.mode == Mode::CopyOnly
                    && *a == GRANT_ATTEMPTS
            }));
        }
    }
    let mut walk = CandidateWalk::new(WalkConfig {
        handoff: 4,
        granted: 3,
        parallel_granted: true,
        ..owner(0)
    });
    let mut b = budget(1);
    let Step::Granted(batch) = walk.next(&mut b).unwrap() else {
        panic!("expected granted probes");
    };
    assert_eq!(
        batch.iter().map(|p| p.canonical).collect::<Vec<_>>(),
        [3, 4, 5]
    );
    assert!(batch.iter().all(|p| p.mode == Mode::CopyOnly
        && p.remaining_opportunities == batch[0].remaining_opportunities));
    assert_eq!(walk.complete_granted(true), Some(End::Copy));
    assert_eq!(b.remaining_attempts(), 1);
}

#[test]
#[should_panic(expected = "complete the granted probes first")]
fn parallel_granted_probes_must_be_reported_before_the_next_step() {
    let mut walk = CandidateWalk::new(WalkConfig {
        handoff: 2,
        granted: 2,
        parallel_granted: true,
        ..owner(0)
    });
    let mut b = budget(4);
    let Step::Granted(_) = walk.next(&mut b).unwrap() else {
        panic!("expected granted probes");
    };
    let _ = walk.next(&mut b);
}

/// A reader at rank 1 in visit order after rank 0 failed gets the credits rank 1 needs when its
/// share is short; a busy rank 0 (shed, silent, overloaded) keeps rank 1 on its share.
#[test]
fn in_order_owner_funding_after_rank_zero() {
    for (outcome, route, remote) in [
        (UNR, RouteMode::FundedRoute, owner_funding_min(1) - 1),
        (FAILED, RouteMode::FundedRoute, owner_funding_min(1) - 1),
        (T_UNR, RouteMode::FundedRoute, owner_funding_min(1) - 1),
        (SHED, RouteMode::SharedRoute, 1),
        (TIMEOUT, RouteMode::SharedRoute, 1),
        (OVL, RouteMode::SharedRoute, 1),
        (T_OVL, RouteMode::SharedRoute, 1),
    ] {
        let mut walk = CandidateWalk::new(reader(3));
        let mut b = budget(6);
        let Step::Probe(first) = walk.next(&mut b).unwrap() else {
            panic!()
        };
        assert_eq!((first.canonical, first.route), (0, RouteMode::SharedRoute));
        // Rank 0's share is not short.
        assert_eq!(charge(&mut walk, &mut b, &first).remote_attempts, 2);
        walk.complete(&mut b, outcome).unwrap();
        assert_eq!(b.remaining_attempts(), 3);
        assert!(shared_share_short(&b, 1, 2));
        let Step::Probe(second) = walk.next(&mut b).unwrap() else {
            panic!()
        };
        assert_eq!((second.canonical, second.route), (1, route), "{outcome:?}");
        let plan = charge(&mut walk, &mut b, &second);
        assert_eq!(plan.remote_attempts, remote, "{outcome:?}");
        if outcome == UNR {
            assert_eq!(second.mode, Mode::Acquire);
            walk.complete(&mut b, UNR).unwrap();
            // Budgets never grow: nothing is left for rank 2.
            assert_eq!(b.remaining_attempts(), 0);
            assert!(matches!(
                walk.next(&mut b).unwrap(),
                Step::Probe(_) | Step::End(_)
            ));
        }
    }
}

#[test]
fn a_minimum_funded_owner_fetches_at_most_once_and_only_with_authority() {
    for rank in [1usize, 2] {
        for (rank0, origin) in [
            (COPY, false),
            (MISS, true),
            (T_UNR, true),
            (UNR, true),
            (FAILED, true),
            (TIMEOUT, false),
        ] {
            let mut walk = CandidateWalk::new(owner(rank));
            let mut b = budget(owner_funding_min(rank) - 1);
            let deadline = b.deadline();
            let (probes, end) = drive(&mut walk, &mut b, |p, request| {
                // Spend each probe's exchange as the caller would.
                plan(request, deadline, p).unwrap();
                if p.canonical == 0 { rank0 } else { MISS }
            });
            let what = format!("rank {rank} {rank0:?}: {end:?}");
            assert!(
                probes.iter().all(|(p, ..)| p.mode == Mode::CopyOnly),
                "{what}"
            );
            assert!(probes.len() <= rank, "{what}");
            if origin {
                assert!(
                    matches!(end, End::Origin { rank: r, .. } if r == rank),
                    "{what}"
                );
                // Exactly the owner's own origin attempt is left.
                assert_eq!(b.remaining_attempts(), 1, "{what}");
                assert_eq!(probes.len(), rank, "{what}");
            } else {
                assert!(!matches!(end, End::Origin { .. }), "{what}");
            }
        }
    }
}

// ---- Fill: the acquisition as one state machine ----

fn fill(stale_wait: bool) -> Fill {
    Fill::new(
        FillConfig {
            operation: OperationKind::Page,
            walk_only: false,
            scope: Instant::now() + Duration::from_secs(60),
            stale_wait,
        },
        (),
        Instant::now(),
    )
}

/// Owners 10, 11, 12 under membership `version`, ranked at `rank`.
fn owners(version: u64, rank: Option<usize>) -> Ranked {
    Ranked {
        members: 3,
        ..Ranked::new(version, &[10, 11, 12], rank)
    }
}

fn answer(kind: ResponseKind) -> Event {
    Event::Reply(Reply::Answer {
        kind,
        authenticated: true,
    })
}

const START: Event = Event::Start { local_hit: false };
const UNAVAILABLE: Event = Event::Reply(Reply::Failed {
    error: Error::Unavailable,
    sent: true,
    scope_live: true,
});

/// Feed `events`; one line per event: the action, then the evidence that is
/// set, then the fill's walked version, waits and handoff targets.
fn script(f: &mut Fill, b: &mut AcquisitionBudget, events: &[Event]) -> String {
    let mut s = String::new();
    for event in events {
        let (action, e) = f.step(event.clone(), b, Instant::now());
        write!(s, "{action:?}").unwrap();
        if let Some(outcome) = e.outcome {
            write!(s, " outcome={outcome:?}").unwrap();
        }
        if let Some(silence) = e.silence {
            write!(s, " silence={silence:?}").unwrap();
        }
        for (set, flag) in [(e.granted, "granted"), (e.rank0_probe, "rank0_probe")] {
            if set {
                write!(s, " {flag}").unwrap();
            }
        }
        if e.notes != 0 {
            write!(s, " notes={:#x}", e.notes).unwrap();
        }
        s.push('\n');
    }
    write!(
        s,
        "v{} waits={} handoff={:?}",
        f.version, f.waits, &*f.handoff
    )
    .unwrap();
    s
}

#[test]
fn fills() {
    let owner_walk = |rank| {
        vec![
            START,
            Event::Ranked(Ok(owners(5, Some(rank)))),
            Event::Ranked(Err(Error::Unavailable)),
        ]
    };
    let then = |mut prefix: Vec<Event>, rest: &[Event]| {
        prefix.extend_from_slice(rest);
        prefix
    };
    let reader = |rest: &[Event]| then(vec![START, Event::Ranked(Ok(owners(5, None)))], rest);
    let stale = |latest, previous_recent_member, rest: &[Event]| {
        reader(&then(
            vec![
                answer(ResponseKind::StaleMembership),
                Event::Membership {
                    latest: Some(latest),
                    previous_recent_member,
                },
            ],
            rest,
        ))
    };
    let origin = |rest: &[Event]| {
        then(
            owner_walk(0),
            &then(vec![Event::Ranked(Ok(owners(5, Some(0))))], rest),
        )
    };
    // Rank 1 delegates to rank 0, which ends with `rank0`; after an origin version miss the
    // remaining copy-only probe of rank 2 ends with `last`.
    let remaining = |rank0, last: &[Event]| {
        then(
            owner_walk(1),
            &then(
                vec![
                    rank0,
                    Event::Ranked(Ok(owners(5, Some(1)))),
                    Event::Origin(Err(Error::VersionUnavailable)),
                ],
                last,
            ),
        )
    };
    let production = true;
    let no_wait = false;
    #[rustfmt::skip]
    let rows: Vec<(&str, bool, Vec<Event>, &str)> = vec![
        ("local hit", production, vec![Event::Start { local_hit: true }], "Done(Ok(Local))\nv0 waits=0 handoff=[]"),
        ("ciphertext walks at once", production, reader(&[]), "Rank { ranking: Current, version: None }\nProbe(Probe { index: 0, canonical: 0, mode: Acquire, remaining_opportunities: 3, route: SharedRoute, previous: false })\nv5 waits=0 handoff=[]"),
        // Rank 0 has no predecessor: origin authority after ranking again, then publish or fail.
        ("origin", production, origin(&[Event::Origin(Ok(())), Event::Published(Ok(()))]), "Rank { ranking: Current, version: None }\nRank { ranking: Previous, version: Some(4) }\nRank { ranking: Authority, version: Some(5) }\nOrigin { rank: 0 }\nPublish(Origin)\nDone(Ok(Origin))\nv5 waits=0 handoff=[]"),
        ("publish fails", production, origin(&[Event::Origin(Ok(())), Event::Published(Err(Error::Overloaded))]), "Rank { ranking: Current, version: None }\nRank { ranking: Previous, version: Some(4) }\nRank { ranking: Authority, version: Some(5) }\nOrigin { rank: 0 }\nPublish(Origin)\nDone(Err(Overloaded))\nv5 waits=0 handoff=[]"),
        ("origin fails", production, origin(&[Event::Origin(Err(Error::OriginForbidden))]), "Rank { ranking: Current, version: None }\nRank { ranking: Previous, version: Some(4) }\nRank { ranking: Authority, version: Some(5) }\nOrigin { rank: 0 }\nDone(Err(OriginForbidden))\nv5 waits=0 handoff=[]"),
        // A ranking that changed before origin gives no authority.
        ("ranking changed", production, then(owner_walk(0), &[Event::Ranked(Ok(Ranked::new(5, &[11, 10, 12], Some(1))))]), "Rank { ranking: Current, version: None }\nRank { ranking: Previous, version: Some(4) }\nRank { ranking: Authority, version: Some(5) }\nDone(Err(IncompatibleMembership))\nv5 waits=0 handoff=[]"),
        ("remaining copy", production, remaining(UNAVAILABLE, &[answer(ResponseKind::Page), Event::Validated(Ok(None)), Event::Published(Ok(()))]), "Rank { ranking: Current, version: None }\nRank { ranking: Previous, version: Some(4) }\nProbe(Probe { index: 0, canonical: 0, mode: Acquire, remaining_opportunities: 2, route: FundedRoute, previous: false })\nRank { ranking: Authority, version: Some(5) } outcome=Ok(Transport(Unreachable)) rank0_probe\nOrigin { rank: 1 }\nProbe(Probe { index: 2, canonical: 2, mode: CopyOnly, remaining_opportunities: 1, route: SharedRoute, previous: false }) notes=0x1000\nValidate silence=Answered\nPublish(Peer) outcome=Ok(Copy)\nDone(Ok(Peer))\nv5 waits=0 handoff=[]"),
        ("remaining miss", production, remaining(UNAVAILABLE, &[answer(ResponseKind::Miss)]), "Rank { ranking: Current, version: None }\nRank { ranking: Previous, version: Some(4) }\nProbe(Probe { index: 0, canonical: 0, mode: Acquire, remaining_opportunities: 2, route: FundedRoute, previous: false })\nRank { ranking: Authority, version: Some(5) } outcome=Ok(Transport(Unreachable)) rank0_probe\nOrigin { rank: 1 }\nProbe(Probe { index: 2, canonical: 2, mode: CopyOnly, remaining_opportunities: 1, route: SharedRoute, previous: false }) notes=0x1000\nDone(Err(Unavailable)) outcome=Ok(Probe(CopyMiss)) silence=Answered\nv5 waits=0 handoff=[]"),
        ("remaining unreachable", production, remaining(UNAVAILABLE, &[UNAVAILABLE]), "Rank { ranking: Current, version: None }\nRank { ranking: Previous, version: Some(4) }\nProbe(Probe { index: 0, canonical: 0, mode: Acquire, remaining_opportunities: 2, route: FundedRoute, previous: false })\nRank { ranking: Authority, version: Some(5) } outcome=Ok(Transport(Unreachable)) rank0_probe\nOrigin { rank: 1 }\nProbe(Probe { index: 2, canonical: 2, mode: CopyOnly, remaining_opportunities: 1, route: SharedRoute, previous: false }) notes=0x1000\nDone(Err(Unavailable)) outcome=Ok(Transport(Unreachable))\nv5 waits=0 handoff=[]"),
        ("remaining aborted", production, remaining(UNAVAILABLE, &[Event::Abort(Error::Canceled)]), "Rank { ranking: Current, version: None }\nRank { ranking: Previous, version: Some(4) }\nProbe(Probe { index: 0, canonical: 0, mode: Acquire, remaining_opportunities: 2, route: FundedRoute, previous: false })\nRank { ranking: Authority, version: Some(5) } outcome=Ok(Transport(Unreachable)) rank0_probe\nOrigin { rank: 1 }\nProbe(Probe { index: 2, canonical: 2, mode: CopyOnly, remaining_opportunities: 1, route: SharedRoute, previous: false }) notes=0x1000\nDone(Err(Canceled))\nv5 waits=0 handoff=[]"),
        ("version unavailable", production, remaining(answer(ResponseKind::Miss), &[answer(ResponseKind::Miss)]), "Rank { ranking: Current, version: None }\nRank { ranking: Previous, version: Some(4) }\nProbe(Probe { index: 0, canonical: 0, mode: Acquire, remaining_opportunities: 2, route: FundedRoute, previous: false })\nRank { ranking: Authority, version: Some(5) } outcome=Ok(Probe(CopyMiss)) silence=Answered rank0_probe\nOrigin { rank: 1 }\nProbe(Probe { index: 2, canonical: 2, mode: CopyOnly, remaining_opportunities: 1, route: SharedRoute, previous: false }) notes=0x1000\nDone(Err(VersionUnavailable)) outcome=Ok(Probe(CopyMiss)) silence=Answered\nv5 waits=0 handoff=[]"),
        // A stale answer to the remaining-copy walk is terminal.
        ("remaining stale", production, origin(&[Event::Origin(Err(Error::VersionUnavailable)), answer(ResponseKind::StaleMembership)]), "Rank { ranking: Current, version: None }\nRank { ranking: Previous, version: Some(4) }\nRank { ranking: Authority, version: Some(5) }\nOrigin { rank: 0 }\nProbe(Probe { index: 1, canonical: 1, mode: CopyOnly, remaining_opportunities: 2, route: SharedRoute, previous: false }) notes=0x1000\nDone(Err(IncompatibleMembership)) outcome=Err(IncompatibleMembership) silence=Answered\nv5 waits=0 handoff=[]"),
        // Every owner of a reader unreachable: exhausted. An empty ranking; a terminal error.
        ("exhausted", production, reader(&[Event::Reply(Reply::Failed { error: Error::Io, sent: true, scope_live: true }), Event::Reply(Reply::Failed { error: Error::Io, sent: true, scope_live: true }), Event::Reply(Reply::Failed { error: Error::Io, sent: true, scope_live: true })]), "Rank { ranking: Current, version: None }\nProbe(Probe { index: 0, canonical: 0, mode: Acquire, remaining_opportunities: 3, route: SharedRoute, previous: false })\nProbe(Probe { index: 1, canonical: 1, mode: Acquire, remaining_opportunities: 2, route: SharedRoute, previous: false }) outcome=Ok(Transport(Unreachable))\nProbe(Probe { index: 2, canonical: 2, mode: Acquire, remaining_opportunities: 1, route: SharedRoute, previous: false }) outcome=Ok(Transport(Unreachable))\nDone(Err(Unavailable)) outcome=Ok(Transport(Unreachable)) notes=0x200\nv5 waits=0 handoff=[]"),
        ("empty ranking", production, vec![START, Event::Ranked(Ok(Ranked::new(5, &[], None)))], "Rank { ranking: Current, version: None }\nDone(Err(Unavailable))\nv0 waits=0 handoff=[]"),
        // The caller's scope ending is terminal (a failed verification used to be, too; it now
        // moves to the next owner).
        ("terminal", production, reader(&[Event::Reply(Reply::Failed { error: Error::Canceled, sent: true, scope_live: true })]), "Rank { ranking: Current, version: None }\nProbe(Probe { index: 0, canonical: 0, mode: Acquire, remaining_opportunities: 3, route: SharedRoute, previous: false })\nDone(Err(Canceled)) outcome=Err(Canceled)\nv5 waits=0 handoff=[]"),
        ("unverified answer", production, reader(&[Event::Reply(Reply::Failed { error: Error::Unauthorized, sent: true, scope_live: true })]), "Rank { ranking: Current, version: None }\nProbe(Probe { index: 0, canonical: 0, mode: Acquire, remaining_opportunities: 3, route: SharedRoute, previous: false })\nProbe(Probe { index: 1, canonical: 1, mode: Acquire, remaining_opportunities: 2, route: SharedRoute, previous: false }) outcome=Ok(Transport(UnusableCopy))\nv5 waits=0 handoff=[]"),
        // A stale reader refreshes to a newer membership; behind and a recent member of version
        // - 1 it walks there; owning the page there it waits instead; not a member it waits, and
        // without waits it skips.
        ("refresh", production, stale(6, false, &[]), "Rank { ranking: Current, version: None }\nProbe(Probe { index: 0, canonical: 0, mode: Acquire, remaining_opportunities: 3, route: SharedRoute, previous: false })\nRefresh silence=Answered\nRank { ranking: Current, version: Some(6) } outcome=Ok(StaleMembership) notes=0x4\nv5 waits=0 handoff=[]"),
        ("fallback", production, stale(5, true, &[Event::Ranked(Ok(owners(4, None)))]), "Rank { ranking: Current, version: None }\nProbe(Probe { index: 0, canonical: 0, mode: Acquire, remaining_opportunities: 3, route: SharedRoute, previous: false })\nRefresh silence=Answered\nRank { ranking: Fallback, version: Some(4) }\nProbe(Probe { index: 0, canonical: 0, mode: Acquire, remaining_opportunities: 3, route: SharedRoute, previous: false }) outcome=Ok(StaleDestination) notes=0x9\nv4 waits=0 handoff=[]"),
        ("fallback denied", production, stale(5, true, &[Event::Ranked(Ok(owners(4, Some(2)))), Event::Timer]), "Rank { ranking: Current, version: None }\nProbe(Probe { index: 0, canonical: 0, mode: Acquire, remaining_opportunities: 3, route: SharedRoute, previous: false })\nRefresh silence=Answered\nRank { ranking: Fallback, version: Some(4) }\nWait(4s) notes=0x30\nProbe(Probe { index: 0, canonical: 0, mode: Acquire, remaining_opportunities: 3, route: SharedRoute, previous: false })\nv5 waits=1 handoff=[]"),
        ("wait", production, stale(5, false, &[]), "Rank { ranking: Current, version: None }\nProbe(Probe { index: 0, canonical: 0, mode: Acquire, remaining_opportunities: 3, route: SharedRoute, previous: false })\nRefresh silence=Answered\nWait(4s)\nv5 waits=1 handoff=[]"),
        ("skip", no_wait, stale(5, false, &[]), "Rank { ranking: Current, version: None }\nProbe(Probe { index: 0, canonical: 0, mode: Acquire, remaining_opportunities: 3, route: SharedRoute, previous: false })\nRefresh silence=Answered\nProbe(Probe { index: 1, canonical: 1, mode: Acquire, remaining_opportunities: 2, route: SharedRoute, previous: false }) outcome=Ok(StaleDestination) notes=0x41\nv5 waits=0 handoff=[]"),
        // A reader's probe of rank 0 timing out asks a ping; the next owner's own shed is busy,
        // not hung; a transport `Overloaded` is no silence evidence.
        ("silence", production, reader(&[Event::Reply(Reply::TimedOut), answer(ResponseKind::Overloaded), Event::Reply(Reply::Answer { kind: ResponseKind::Overloaded, authenticated: false })]), "Rank { ranking: Current, version: None }\nProbe(Probe { index: 0, canonical: 0, mode: Acquire, remaining_opportunities: 3, route: SharedRoute, previous: false })\nProbe(Probe { index: 1, canonical: 1, mode: Acquire, remaining_opportunities: 2, route: SharedRoute, previous: false }) outcome=Ok(TimedOut) silence=TimedOut { needed: 1 }\nProbe(Probe { index: 2, canonical: 2, mode: Acquire, remaining_opportunities: 1, route: SharedRoute, previous: false }) outcome=Ok(Shed) silence=Shed\nDone(Err(Unavailable)) outcome=Ok(Probe(Overloaded)) notes=0x200\nv5 waits=0 handoff=[]"),
        // Rank 0 answers an owner's delegation that its own acquisition failed.
        ("rank 0 failed", production, then(owner_walk(1), &[answer(ResponseKind::Unavailable)]), "Rank { ranking: Current, version: None }\nRank { ranking: Previous, version: Some(4) }\nProbe(Probe { index: 0, canonical: 0, mode: Acquire, remaining_opportunities: 2, route: FundedRoute, previous: false })\nRank { ranking: Authority, version: Some(5) } outcome=Ok(Failed) silence=Answered rank0_probe\nv5 waits=0 handoff=[]"),
    ];
    let mut wrong = String::new();
    for (name, features, events, expected) in rows {
        let actual = script(&mut fill(features), &mut budget(8), &events);
        if actual != expected {
            writeln!(wrong, "            // {name}\n            {actual:?},").unwrap();
        }
    }
    assert!(wrong.is_empty(), "\n{wrong}");
}

#[test]
#[should_panic(expected = "out of order")]
fn fill_origin_without_a_request_panics() {
    fill(true).step(Event::Origin(Ok(())), &mut budget(8), Instant::now());
}

/// A delegated rank 0 holds only its origin credit, yet asks every previous owner on its own grant
/// before origin, so a page that moved to newly joined owners is not fetched again.
#[test]
fn fill_rank0_asks_previous_owners_on_grants() {
    let run = |stale_wait: bool, previous: &[u32], copy: bool| {
        let mut f = fill(stale_wait);
        let mut events = vec![
            START,
            Event::Ranked(Ok(owners(5, Some(0)))),
            Event::Ranked(Ok(Ranked::new(4, previous, None))),
        ];
        let trace = script(&mut f, &mut budget(1), &events);
        let targets = f.handoff.len();
        events.clear();
        events.push(Event::BatchDone { copy });
        let after = if trace.contains("Batch") {
            script(&mut f, &mut budget(1), &events)
        } else {
            String::new()
        };
        (trace, targets, after)
    };
    let production = true;
    // Moved owners: one granted batch of every previous owner, still counted as handoff probes.
    let (trace, targets, after) = run(production, &[20, 21, 22], false);
    assert!(trace.contains("Batch { first: 0, count: 3"), "{trace}");
    assert_eq!(targets, 3);
    // A miss everywhere: origin authority, never a hang.
    assert!(after.contains("Rank { ranking: Authority"), "{after}");
    // A copy wins.
    let (_, _, after) = run(production, &[20, 21, 22], true);
    assert!(after.starts_with("Publish(Peer)"), "{after}");
    // Unchanged owners: no handoff, straight to authority.
    let (trace, targets, _) = run(production, &[10, 11, 12], false);
    assert!(!trace.contains("Batch"), "{trace}");
    assert!(trace.contains("Rank { ranking: Authority"), "{trace}");
    assert_eq!(targets, 0);
}

/// Rank 1 leaves origin to a rank 0 that is busy or does not answer, however often it asks; once
/// this node holds rank 0 silent its probe fails at once and rank 1 fetches. A hung rank 0 costs
/// at most one extra origin fetch, by the next owner, after silence detection.
#[test]
fn a_busy_or_silent_rank0_withholds_origin_until_it_is_held_silent() {
    let walk = |reply: Reply| {
        let mut f = fill(true);
        let mut b = budget(8);
        let mut origin = false;
        for event in [
            START,
            Event::Ranked(Ok(owners(5, Some(1)))),
            Event::Ranked(Err(Error::Unavailable)),
            Event::Reply(reply),
            Event::Ranked(Ok(owners(5, Some(1)))),
        ] {
            let (action, _) = f.step(event, &mut b, Instant::now());
            origin |= matches!(action, Action::Origin { .. });
            if matches!(action, Action::Done(_) | Action::Origin { .. }) {
                break;
            }
        }
        (origin, f.origin_reason)
    };
    for step in 0..20 {
        for reply in [
            Reply::TimedOut,
            Reply::Answer {
                kind: ResponseKind::Overloaded,
                authenticated: false,
            },
            Reply::Answer {
                kind: ResponseKind::FlightFull,
                authenticated: true,
            },
        ] {
            assert_eq!(walk(reply), (false, None), "{reply:?} at step {step}");
        }
    }
    // A destination held silent fails before it is sent: rank 1 fetches.
    assert_eq!(
        walk(Reply::Failed {
            error: Error::Unavailable,
            sent: false,
            scope_live: true,
        }),
        (true, Some(OriginReason::Rank0Unreachable))
    );
}

/// Every walk that ends at origin says what its probe of rank 0 showed.
#[test]
fn origin_walks_report_why_they_had_authority() {
    let cases: [(WalkConfig, &[Outcome], Option<OriginReason>); 11] = [
        (owner(0), &[], Some(OriginReason::Rank0Self)),
        (owner(1), &[MISS], Some(OriginReason::Rank0Miss)),
        (
            owner(1),
            &[Outcome::Probe(ProbeOutcome::UnusableCopy)],
            Some(OriginReason::Rank0Unusable),
        ),
        (owner(1), &[SHED], Some(OriginReason::Rank0Shed)),
        (owner(1), &[T_UNR], Some(OriginReason::Rank0Unreachable)),
        (owner(1), &[UNR], Some(OriginReason::Rank0Unreachable)),
        (owner(1), &[BEHIND], Some(OriginReason::Rank0Stale)),
        (owner(1), &[FAILED], Some(OriginReason::Rank0Failed)),
        // Withheld: rank 0 is busy or unanswered; a delegated version miss ends the walk without
        // origin.
        (owner(1), &[VU], None),
        (owner(1), &[OVL], None),
        (owner(1), &[TIMEOUT], None),
    ];
    for (cfg, script, expected) in cases {
        let mut walk = CandidateWalk::new(cfg);
        let mut b = budget(8);
        let mut outcomes = script.iter().copied();
        let (_, end) = drive(&mut walk, &mut b, |_, _| outcomes.next().unwrap_or(MISS));
        let reason = matches!(end, End::Origin { .. }).then(|| walk.origin_reason());
        assert_eq!(reason, expected, "{script:?} => {end:?}");
    }
    // A rank 2 owner reports rank 0's answer, not a later predecessor's.
    let mut walk = CandidateWalk::new(owner(2));
    let mut b = budget(8);
    let mut outcomes = [SHED, MISS].into_iter();
    let (_, end) = drive(&mut walk, &mut b, |_, _| outcomes.next().unwrap());
    assert!(matches!(end, End::Origin { rank: 2, .. }), "{end:?}");
    assert_eq!(walk.origin_reason(), OriginReason::Rank0Shed);
    // Labels are distinct.
    let labels: std::collections::HashSet<_> = [
        OriginReason::Rank0Self,
        OriginReason::Rank0Miss,
        OriginReason::Rank0Failed,
        OriginReason::Rank0Shed,
        OriginReason::Rank0Unreachable,
        OriginReason::Rank0Unusable,
        OriginReason::Rank0Stale,
        OriginReason::Rank0NotAsked,
    ]
    .iter()
    .map(|r| r.label())
    .collect();
    assert_eq!(labels.len(), 8);
}

/// Drive a reader fill over owners 10, 11, 12, answering every probe with
/// `replies` in turn (the last repeats), until it is done.
fn reader_done(replies: &[Event]) -> Action {
    let mut f = fill(true);
    let mut b = budget(64);
    let mut action = f.step(START, &mut b, Instant::now()).0;
    action = match action {
        Action::Rank { .. } => {
            f.step(Event::Ranked(Ok(owners(5, None))), &mut b, Instant::now())
                .0
        }
        other => other,
    };
    for i in 0..32 {
        match action {
            Action::Done(_) => return action,
            Action::Probe(_) => {}
            other => panic!("unexpected {other:?}"),
        }
        let reply = replies[i.min(replies.len() - 1)].clone();
        action = f.step(reply, &mut b, Instant::now()).0;
    }
    panic!("fill never finished");
}

const LOCAL_BUSY: Event = Event::Reply(Reply::Failed {
    error: Error::Overloaded,
    sent: false,
    scope_live: true,
});

#[test]
fn local_admission_saturation_is_overloaded_not_unavailable() {
    // Every owner refused by this node's own peer admission: busy, retryable.
    assert_eq!(
        format!("{:?}", reader_done(&[LOCAL_BUSY])),
        format!("{:?}", Action::Done(Err(Error::Overloaded)))
    );
    // An exchange that failed `Overloaded` after it went out (receive memory, a
    // refusing route) is load too, alone or mixed with local refusals.
    let sent_busy = Event::Reply(Reply::Failed {
        error: Error::Overloaded,
        sent: true,
        scope_live: true,
    });
    assert_eq!(
        format!("{:?}", reader_done(&[sent_busy, LOCAL_BUSY])),
        format!("{:?}", Action::Done(Err(Error::Overloaded)))
    );
}

#[test]
fn owners_that_only_shed_are_overloaded_not_unavailable() {
    let shed = answer(ResponseKind::Overloaded);
    let overload = Event::Reply(Reply::Answer {
        kind: ResponseKind::Overloaded,
        authenticated: false,
    });
    let full = answer(ResponseKind::FlightFull);
    // Every owner shed or had a full flight, or a transport refused for load, mixed with local
    // refusals: busy.
    for replies in [
        &[shed.clone()][..],
        std::slice::from_ref(&overload),
        std::slice::from_ref(&full),
        &[shed.clone(), LOCAL_BUSY, overload.clone(), full.clone()],
    ] {
        assert_eq!(
            format!("{:?}", reader_done(replies)),
            format!("{:?}", Action::Done(Err(Error::Overloaded))),
            "{replies:?}"
        );
    }
    // Any other evidence still wins.
    for replies in [
        &[shed.clone(), UNAVAILABLE][..],
        &[Event::Reply(Reply::TimedOut), shed.clone()],
    ] {
        assert_eq!(
            format!("{:?}", reader_done(replies)),
            format!("{:?}", Action::Done(Err(Error::Unavailable))),
            "{replies:?}"
        );
    }
}

#[test]
fn unreachable_owners_still_fail_unavailable() {
    // All owners down.
    assert_eq!(
        format!("{:?}", reader_done(&[UNAVAILABLE])),
        format!("{:?}", Action::Done(Err(Error::Unavailable)))
    );
    // Some owners refused locally, one genuinely unreachable: real evidence wins.
    assert_eq!(
        format!("{:?}", reader_done(&[LOCAL_BUSY, UNAVAILABLE, LOCAL_BUSY])),
        format!("{:?}", Action::Done(Err(Error::Unavailable)))
    );
    // A local failure that is not admission pressure stays unavailable.
    let local_io = Event::Reply(Reply::Failed {
        error: Error::Io,
        sent: false,
        scope_live: true,
    });
    assert_eq!(
        format!("{:?}", reader_done(&[local_io])),
        format!("{:?}", Action::Done(Err(Error::Unavailable)))
    );
}
