//! [`MetadataCohort`]: sans-IO metadata refresh cohorts.
//!
//! Mirrors the dataplane refresh cohort (`resolve_inner` and `refresh` in the read path):
//!
//! - **Purpose**: callers coalesce only with the same object and [`RefreshPurpose`], so a pin
//!   never shares a leader with a current observation.
//! - **Admission**: a settled cohort (a published result, a terminal failure, or exhausted
//!   elections) closes admission at once: a later caller starts a new cohort for the same key and
//!   never observes an earlier cohort's result. Readers already attached still observe it. At most
//!   `cohorts` keys admit at a time, and at most `cohorts * MAX_WAITERS` waiters are attached
//!   across open and settled cohorts.
//! - **Election**: the first eligible waiter leads, with at most [`MAX_REFRESH_ATTEMPTS`]
//!   elections per cohort; a leader needs a nonzero attempt budget.
//! - **Settlement** ([`refresh_settlement`]): a credential-specific origin rejection or a failure
//!   of the leader's own budget fails only the leader and lets another waiter retry; any other
//!   failure, or a success, finishes the cohort for every waiter.
//! - **Epoch check**: a leader records the clock epoch when it starts. A current observation is
//!   published as current freshness only if no clock discontinuity was observed since; otherwise
//!   only the immutable version is published.
//!
//! `M` is the observation every waiter shares. A driver whose failures do not fit [`Error`] may
//! carry them in `M` (for example `Result<Observation, DriverError>`) and settle with
//! [`MetadataCohort::finish`] and [`MetadataCohort::retry`] instead of [`MetadataCohort::settle`].

use super::{
    Error, MAX_REFRESH_ATTEMPTS, MAX_WAITERS, RefreshPurpose, Result, Settlement,
    refresh_settlement,
};
use indexmap::IndexMap;
use std::collections::BTreeMap;
use std::hash::{BuildHasherDefault, Hash};
use std::time::Instant;

/// Fixed-seed hashing: cohort iteration order is insertion order in production
/// and simulation alike.
type FixedHash = BuildHasherDefault<std::collections::hash_map::DefaultHasher>;

/// Opaque wake target chosen by the driver (for example, a simulated task id).
pub type Token = u64;

/// A [`std::task::Waker`] as a cohort wake target.
#[derive(Clone, Debug)]
pub struct WakeTarget(pub std::task::Waker);

impl WakeTarget {
    pub fn wake(self) {
        self.0.wake();
    }
}

impl PartialEq for WakeTarget {
    fn eq(&self, other: &Self) -> bool {
        self.0.will_wake(&other.0)
    }
}

/// Credential-free cohort identity: object plus purpose.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct CohortKey<Obj> {
    pub object: Obj,
    pub purpose: RefreshPurpose,
}

/// One attached waiter: its cohort (one admission of a key) and its waiter id.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Member {
    pub cohort: u64,
    pub waiter: u64,
}

/// Capability of one elected leader: its election within the cohort and its waiter id.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Ticket {
    pub generation: u64,
    pub waiter: u64,
}

/// A leader's capability and the clock epoch it started in.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Started {
    pub cohort: u64,
    pub ticket: Ticket,
    pub epoch: u64,
}

/// What a polled cohort waiter should do next.
#[derive(Debug, Eq, PartialEq)]
pub enum Step<M> {
    /// Refresh with the caller's own budget, then settle the cohort.
    Lead(Started),
    Ready(M),
    Failed(Error),
    Pending,
}

/// Where a successful observation is published.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Publish {
    /// Publish current freshness (and the version).
    Current,
    /// Publish only the immutable version.
    Version,
}

/// How a leader's attempt settled.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    /// Every waiter observes the result; successes say where to publish.
    Finished(Option<Publish>),
    /// Only the leader failed; another waiter may lead.
    Retry,
}

/// One attached caller.
struct Waiter<T> {
    deadline: Instant,
    /// Whether this caller already had its election.
    issued: bool,
    /// Sticky failure of this caller alone.
    error: Option<Error>,
    waker: Option<T>,
}

impl<T> Waiter<T> {
    fn eligible(&self) -> bool {
        !self.issued && self.error.is_none()
    }
}

enum Phase<M> {
    /// No leader runs; the next eligible waiter to poll leads.
    Electing,
    /// Waiter `leader` runs election `generation`.
    Leading(u64),
    Complete(M),
    Failed(Error),
}

struct Cohort<M, T> {
    phase: Phase<M>,
    waiters: BTreeMap<u64, Waiter<T>>,
    /// Elections so far.
    generation: u64,
}

impl<M, T> Cohort<M, T> {
    fn settled(&self) -> bool {
        matches!(self.phase, Phase::Complete(_) | Phase::Failed(_))
    }

    fn notify(&mut self, wakes: &mut Vec<T>) {
        wakes.extend(self.waiters.values_mut().filter_map(|w| w.waker.take()));
    }

    /// Fail the running leader with `error` and let another waiter lead.
    fn release(&mut self, error: Error, wakes: &mut Vec<T>) {
        if let Phase::Leading(leader) = self.phase {
            if let Some(waiter) = self.waiters.get_mut(&leader) {
                waiter.error = Some(error);
            }
            self.phase = Phase::Electing;
            self.notify(wakes);
        }
        self.refresh(None, wakes);
    }

    /// Release a leader that left or expired, and fail a cohort no waiter can lead any more.
    fn refresh(&mut self, now: Option<Instant>, wakes: &mut Vec<T>) {
        if let Phase::Leading(leader) = self.phase {
            let live = self.waiters.get(&leader).is_some_and(|waiter| {
                waiter.error.is_none() && now.is_none_or(|now| now < waiter.deadline)
            });
            if !live {
                self.release(Error::Canceled, wakes);
                return;
            }
        }
        if matches!(self.phase, Phase::Electing) && !self.waiters.values().any(Waiter::eligible) {
            self.phase = Phase::Failed(Error::Unavailable);
            self.notify(wakes);
        }
    }
}

/// A joining caller's budget must be able to lead.
fn budget_gate(now: Instant, deadline: Instant, attempts: u32) -> Result<()> {
    if now >= deadline {
        return Err(Error::DeadlineExceeded);
    }
    if attempts == 0 {
        return Err(Error::Unavailable);
    }
    Ok(())
}

/// Worker-local metadata refresh cohorts. `M` is the shared observation.
pub struct MetadataCohort<Obj, M, T = Token> {
    cohorts: IndexMap<(CohortKey<Obj>, u64), Cohort<M, T>, FixedHash>,
    /// The cohort still admitting callers for each key.
    open: IndexMap<CohortKey<Obj>, u64, FixedHash>,
    /// Maximum keys admitting at once.
    limit: usize,
    /// Waiters attached across open and settled cohorts.
    attached: usize,
    next_cohort: u64,
    next_waiter: u64,
    epoch: u64,
    /// Wake targets replaced or detached since the last [`Self::take_retired`], when retained.
    retired: Option<Vec<T>>,
}

impl<Obj, M, T> MetadataCohort<Obj, M, T>
where
    Obj: Eq + Hash + Clone,
    M: Clone,
{
    /// At most `cohorts` keys admit at a time and at most `cohorts * MAX_WAITERS` waiters are
    /// attached.
    pub fn with_limits(cohorts: usize, _now: Instant) -> Self {
        Self {
            cohorts: IndexMap::with_hasher(FixedHash::default()),
            open: IndexMap::with_hasher(FixedHash::default()),
            limit: cohorts,
            attached: 0,
            next_cohort: 0,
            next_waiter: 0,
            epoch: 0,
            retired: None,
        }
    }

    /// Hand replaced and detached wake targets to [`Self::take_retired`] instead of dropping them
    /// inside the cohorts, so a driver whose targets run code on drop (a `Waker`) can drop them
    /// after releasing its borrow.
    pub fn retain_retired(mut self) -> Self {
        self.retired = Some(Vec::new());
        self
    }

    /// Wake targets retired since the last call; empty unless [`Self::retain_retired`].
    pub fn take_retired(&mut self) -> Vec<T> {
        self.retired
            .as_mut()
            .map(std::mem::take)
            .unwrap_or_default()
    }

    /// Live cohorts, open or settled.
    pub fn len(&self) -> usize {
        self.cohorts.len()
    }

    pub fn is_empty(&self) -> bool {
        self.cohorts.is_empty()
    }

    /// Keys still admitting callers.
    pub fn open(&self) -> usize {
        self.open.len()
    }

    /// Waiters attached across open and settled cohorts.
    pub fn attached(&self) -> usize {
        self.attached
    }

    /// Waiters still attached to `member`'s cohort.
    pub fn waiters(&self, key: &CohortKey<Obj>, member: Member) -> usize {
        self.cohorts
            .get(&(key.clone(), member.cohort))
            .map_or(0, |cohort| cohort.waiters.len())
    }

    /// Current clock epoch.
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// A clock discontinuity was observed: observations started before it may not publish
    /// current freshness.
    pub fn clock_jump(&mut self) {
        self.epoch += 1;
    }

    /// Close admission of `cohort` once it settled or was removed.
    fn sync(&mut self, key: &CohortKey<Obj>, cohort: u64) {
        if self.open.get(key) == Some(&cohort) {
            let k = (key.clone(), cohort);
            if self.cohorts.get(&k).is_none_or(Cohort::settled) {
                self.open.shift_remove(key);
            }
        }
    }

    /// Join `key`'s open cohort, starting one if none admits. `Overloaded` past the cohort or
    /// waiter bounds; `FlightFull` when the open cohort holds `MAX_WAITERS` waiters.
    pub fn join(
        &mut self,
        key: &CohortKey<Obj>,
        now: Instant,
        deadline: Instant,
        attempts: u32,
        wakes: &mut Vec<T>,
    ) -> Result<Member> {
        if self.attached >= self.limit.saturating_mul(MAX_WAITERS) {
            return Err(Error::Overloaded);
        }
        if let Some(&cohort) = self.open.get(key) {
            if let Some(entry) = self.cohorts.get_mut(&(key.clone(), cohort)) {
                entry.refresh(Some(now), wakes);
            }
            self.sync(key, cohort);
        }
        let k = match self.open.get(key) {
            Some(&cohort) => {
                let k = (key.clone(), cohort);
                if self
                    .cohorts
                    .get(&k)
                    .is_some_and(|c| c.waiters.len() >= MAX_WAITERS)
                {
                    return Err(Error::FlightFull);
                }
                k
            }
            None => {
                if self.open.len() >= self.limit {
                    return Err(Error::Overloaded);
                }
                budget_gate(now, deadline, attempts)?;
                let cohort = self.next_cohort;
                self.next_cohort += 1;
                self.open.insert(key.clone(), cohort);
                let k = (key.clone(), cohort);
                self.cohorts.insert(
                    k.clone(),
                    Cohort {
                        phase: Phase::Electing,
                        waiters: BTreeMap::new(),
                        generation: 0,
                    },
                );
                k
            }
        };
        budget_gate(now, deadline, attempts)?;
        let waiter = self.next_waiter;
        self.next_waiter += 1;
        let cohort = k.1;
        self.cohorts
            .get_mut(&k)
            .expect("open cohort")
            .waiters
            .insert(
                waiter,
                Waiter {
                    deadline,
                    issued: false,
                    error: None,
                    waker: None,
                },
            );
        self.attached += 1;
        Ok(Member { cohort, waiter })
    }

    /// Poll `member`. A leader needs a nonzero attempt budget.
    pub fn poll(
        &mut self,
        key: &CohortKey<Obj>,
        member: Member,
        now: Instant,
        attempts: u32,
        token: T,
        wakes: &mut Vec<T>,
    ) -> Result<Step<M>> {
        let epoch = self.epoch;
        let entry = self
            .cohorts
            .get_mut(&(key.clone(), member.cohort))
            .ok_or(Error::Internal)?;
        let waiter = entry
            .waiters
            .get_mut(&member.waiter)
            .ok_or(Error::Internal)?;
        if waiter.error == Some(Error::Canceled) {
            return Ok(Step::Failed(Error::Canceled));
        }
        if now >= waiter.deadline {
            waiter.error = Some(Error::DeadlineExceeded);
            entry.refresh(Some(now), wakes);
            self.sync(key, member.cohort);
            return Ok(Step::Failed(Error::DeadlineExceeded));
        }
        entry.refresh(Some(now), wakes);
        let (step, replaced) = Self::step(
            entry,
            member.waiter,
            attempts,
            epoch,
            member.cohort,
            token,
            wakes,
        );
        if let (Some(retired), Some(replaced)) = (&mut self.retired, replaced) {
            retired.push(replaced);
        }
        self.sync(key, member.cohort);
        Ok(step)
    }

    /// The next step of a refreshed cohort's waiter `id`, and the wake target it replaced.
    fn step(
        entry: &mut Cohort<M, T>,
        id: u64,
        attempts: u32,
        epoch: u64,
        cohort: u64,
        token: T,
        wakes: &mut Vec<T>,
    ) -> (Step<M>, Option<T>) {
        let waiter = entry.waiters.get_mut(&id).expect("attached waiter");
        if let Some(error) = waiter.error {
            return (Step::Failed(error), None);
        }
        match &entry.phase {
            Phase::Complete(result) => return (Step::Ready(result.clone()), None),
            Phase::Failed(error) => return (Step::Failed(*error), None),
            Phase::Electing if !waiter.issued => {
                if attempts == 0 {
                    waiter.error = Some(Error::Unavailable);
                    entry.refresh(None, wakes);
                    return (Step::Failed(Error::Unavailable), None);
                }
                if entry.generation >= MAX_REFRESH_ATTEMPTS as u64 {
                    entry.phase = Phase::Failed(Error::Unavailable);
                    entry.notify(wakes);
                    return (Step::Failed(Error::Unavailable), None);
                }
                waiter.issued = true;
                entry.generation += 1;
                entry.phase = Phase::Leading(id);
                let ticket = Ticket {
                    generation: entry.generation,
                    waiter: id,
                };
                return (
                    Step::Lead(Started {
                        cohort,
                        ticket,
                        epoch,
                    }),
                    None,
                );
            }
            _ => {}
        }
        (Step::Pending, waiter.waker.replace(token))
    }

    /// The cohort `started` still leads.
    fn leading(&mut self, key: &CohortKey<Obj>, started: Started) -> Result<&mut Cohort<M, T>> {
        let entry = self
            .cohorts
            .get_mut(&(key.clone(), started.cohort))
            .ok_or(Error::Internal)?;
        if !matches!(entry.phase, Phase::Leading(id) if id == started.ticket.waiter)
            || entry.generation != started.ticket.generation
        {
            return Err(Error::Internal);
        }
        Ok(entry)
    }

    /// Finish the cohort for every waiter with `metadata`, closing admission. `Internal` for a
    /// stale leader.
    pub fn finish(
        &mut self,
        key: &CohortKey<Obj>,
        started: Started,
        metadata: M,
        wakes: &mut Vec<T>,
    ) -> Result<()> {
        self.settle_with(key, started, Phase::Complete(metadata), wakes)
    }

    /// Fail only the leader so another waiter may lead. A credential-specific rejection
    /// (`OriginRejected`, `OriginForbidden`) fails the leader with it; any other error cancels
    /// it. `Internal` for a stale leader.
    pub fn retry(
        &mut self,
        key: &CohortKey<Obj>,
        started: Started,
        error: Error,
        wakes: &mut Vec<T>,
    ) -> Result<()> {
        let error = match error {
            Error::OriginRejected | Error::OriginForbidden => error,
            _ => Error::Canceled,
        };
        self.leading(key, started)?.release(error, wakes);
        self.sync(key, started.cohort);
        Ok(())
    }

    fn settle_with(
        &mut self,
        key: &CohortKey<Obj>,
        started: Started,
        phase: Phase<M>,
        wakes: &mut Vec<T>,
    ) -> Result<()> {
        let entry = self.leading(key, started)?;
        entry.phase = phase;
        entry.notify(wakes);
        self.sync(key, started.cohort);
        Ok(())
    }

    /// Settle the leader's attempt by [`refresh_settlement`]. `remaining` is the leader's attempt
    /// budget after it. `Internal` for a stale leader.
    pub fn settle(
        &mut self,
        key: &CohortKey<Obj>,
        started: Started,
        result: Result<M>,
        remaining: u32,
        wakes: &mut Vec<T>,
    ) -> Result<Outcome> {
        match result {
            Ok(metadata) => {
                self.finish(key, started, metadata, wakes)?;
                let current =
                    matches!(key.purpose, RefreshPurpose::Current) && started.epoch == self.epoch;
                Ok(Outcome::Finished(Some(if current {
                    Publish::Current
                } else {
                    Publish::Version
                })))
            }
            Err(error) => match refresh_settlement(error, remaining) {
                Settlement::Retry => {
                    self.retry(key, started, error, wakes)?;
                    Ok(Outcome::Retry)
                }
                Settlement::Finish => {
                    self.settle_with(key, started, Phase::Failed(error), wakes)?;
                    Ok(Outcome::Finished(None))
                }
            },
        }
    }

    /// Detach `member` (completion or caller drop), removing a cohort without waiters.
    pub fn detach(&mut self, key: &CohortKey<Obj>, member: Member, wakes: &mut Vec<T>) {
        let k = (key.clone(), member.cohort);
        let Some(entry) = self.cohorts.get_mut(&k) else {
            return;
        };
        if let Some(mut waiter) = entry.waiters.remove(&member.waiter) {
            self.attached -= 1;
            if let Some(retired) = &mut self.retired {
                retired.extend(waiter.waker.take());
            }
        }
        if entry.waiters.is_empty() {
            self.cohorts.shift_remove(&k);
        } else {
            entry.refresh(None, wakes);
        }
        self.sync(key, member.cohort);
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)] // Tests build instants to feed the API.
mod tests {
    use super::*;
    use racer_wire::object::model::StrongEtag;
    use std::time::Duration;

    type Cohorts = MetadataCohort<u32, u64>;

    struct Fx {
        c: Cohorts,
        at: Instant,
        wakes: Vec<Token>,
    }

    fn fx() -> Fx {
        let at = Instant::now();
        Fx {
            c: MetadataCohort::with_limits(4, at),
            at,
            wakes: Vec::new(),
        }
    }

    fn key(purpose: RefreshPurpose) -> CohortKey<u32> {
        CohortKey { object: 1, purpose }
    }

    impl Fx {
        fn join(&mut self, k: &CohortKey<u32>, attempts: u32) -> Result<Member> {
            let deadline = self.at + Duration::from_secs(10);
            self.c.join(k, self.at, deadline, attempts, &mut self.wakes)
        }
        fn waiter(&mut self, k: &CohortKey<u32>) -> Member {
            self.join(k, 2).expect("waiter")
        }
        fn poll(&mut self, k: &CohortKey<u32>, id: Member) -> Step<u64> {
            self.c
                .poll(k, id, self.at, 2, id.waiter, &mut self.wakes)
                .unwrap()
        }
        fn lead(&mut self, k: &CohortKey<u32>, id: Member) -> Started {
            match self.poll(k, id) {
                Step::Lead(started) => started,
                other => panic!("expected lead, got {other:?}"),
            }
        }
    }

    #[test]
    fn purposes_never_share_a_leader() {
        let mut f = fx();
        let current = key(RefreshPurpose::Current);
        let pinned = key(RefreshPurpose::Pinned(StrongEtag::test_value("v")));
        let ids = [f.waiter(&current), f.waiter(&pinned)];
        // Each purpose elects its own leader.
        f.lead(&current, ids[0]);
        f.lead(&pinned, ids[1]);
        assert_eq!(f.c.len(), 2);
        assert_eq!(f.c.open(), 2);
    }

    #[test]
    fn success_finishes_cohort_and_checks_epoch() {
        let mut f = fx();
        let k = key(RefreshPurpose::Current);
        let (a, b) = (f.waiter(&k), f.waiter(&k));
        let started = f.lead(&k, a);
        assert_eq!(f.poll(&k, b), Step::Pending);
        assert_eq!(
            f.c.settle(&k, started, Ok(5), 1, &mut f.wakes),
            Ok(Outcome::Finished(Some(Publish::Current)))
        );
        assert_eq!(f.poll(&k, b), Step::Ready(5));
        // Completion closed admission: a late caller starts a new cohort and leads it.
        let late = f.waiter(&k);
        assert_ne!(late.cohort, a.cohort);
        f.lead(&k, late);
        assert_eq!(f.poll(&k, b), Step::Ready(5));
        // A stale settle after completion is rejected.
        assert_eq!(
            f.c.settle(&k, started, Ok(6), 1, &mut f.wakes),
            Err(Error::Internal)
        );

        // A clock jump during the refresh demotes publication to the version only.
        let k = CohortKey {
            object: 2,
            purpose: RefreshPurpose::Current,
        };
        let c = f.waiter(&k);
        let started = f.lead(&k, c);
        f.c.clock_jump();
        assert_eq!(
            f.c.settle(&k, started, Ok(7), 1, &mut f.wakes),
            Ok(Outcome::Finished(Some(Publish::Version)))
        );

        // A pin always publishes only the version.
        let k = key(RefreshPurpose::Pinned(StrongEtag::test_value("v")));
        let d = f.waiter(&k);
        let started = f.lead(&k, d);
        assert_eq!(
            f.c.settle(&k, started, Ok(8), 1, &mut f.wakes),
            Ok(Outcome::Finished(Some(Publish::Version)))
        );
    }

    #[test]
    fn rejection_and_leader_budget_failures_reelect() {
        for error in [
            Error::OriginRejected,
            Error::OriginForbidden,
            Error::DeadlineExceeded,
            Error::Canceled,
            Error::HopBudgetExhausted,
        ] {
            let mut f = fx();
            let k = key(RefreshPurpose::Current);
            let (a, b) = (f.waiter(&k), f.waiter(&k));
            let started = f.lead(&k, a);
            assert_eq!(
                f.c.settle(&k, started, Err(error), 1, &mut f.wakes),
                Ok(Outcome::Retry),
                "{error:?}"
            );
            assert!(matches!(f.poll(&k, a), Step::Failed(_)), "{error:?}");
            let next = f.lead(&k, b);
            assert_ne!(next.ticket, started.ticket);
        }
        // Unavailable retries only when the leader's own attempts are spent.
        let mut f = fx();
        let k = key(RefreshPurpose::Current);
        let (a, b) = (f.waiter(&k), f.waiter(&k));
        let started = f.lead(&k, a);
        assert_eq!(
            f.c.settle(&k, started, Err(Error::Unavailable), 0, &mut f.wakes),
            Ok(Outcome::Retry)
        );
        f.lead(&k, b);
    }

    #[test]
    fn other_failures_finish_every_waiter() {
        let mut f = fx();
        let k = key(RefreshPurpose::Current);
        let (a, b) = (f.waiter(&k), f.waiter(&k));
        let started = f.lead(&k, a);
        assert_eq!(
            f.c.settle(&k, started, Err(Error::Unavailable), 1, &mut f.wakes),
            Ok(Outcome::Finished(None))
        );
        assert_eq!(f.poll(&k, b), Step::Failed(Error::Unavailable));
        f.c.detach(&k, a, &mut f.wakes);
        f.c.detach(&k, b, &mut f.wakes);
        assert!(f.c.is_empty());
    }

    #[test]
    fn elections_are_capped_per_cohort() {
        let mut f = fx();
        let k = key(RefreshPurpose::Current);
        let ids: Vec<Member> = (0..=MAX_REFRESH_ATTEMPTS as u64)
            .map(|_| f.waiter(&k))
            .collect();
        for &id in &ids[..MAX_REFRESH_ATTEMPTS] {
            let started = f.lead(&k, id);
            f.c.settle(&k, started, Err(Error::OriginRejected), 1, &mut f.wakes)
                .unwrap();
        }
        let last = *ids.last().unwrap();
        assert_eq!(f.poll(&k, last), Step::Failed(Error::Unavailable));
    }

    #[test]
    fn zero_budget_caller_cannot_join_to_lead() {
        let mut f = fx();
        let k = key(RefreshPurpose::Current);
        assert_eq!(f.join(&k, 0), Err(Error::Unavailable));
    }

    #[test]
    fn failure_and_exhaustion_close_admission() {
        let mut f = fx();
        let k = key(RefreshPurpose::Current);
        let a = f.waiter(&k);
        let started = f.lead(&k, a);
        f.c.settle(&k, started, Err(Error::Unavailable), 1, &mut f.wakes)
            .unwrap();
        assert_eq!(f.c.open(), 0);
        let b = f.waiter(&k);
        assert_ne!(b.cohort, a.cohort);
        assert!(matches!(f.poll(&k, b), Step::Lead(_)));
        // The settled cohort still answers its attached reader.
        assert_eq!(f.poll(&k, a), Step::Failed(Error::Unavailable));
    }

    #[test]
    fn opaque_payloads_finish_and_retry() {
        let at = Instant::now();
        let mut c: MetadataCohort<u32, std::result::Result<u64, &'static str>> =
            MetadataCohort::with_limits(4, at);
        let mut wakes = Vec::new();
        let k = key(RefreshPurpose::Current);
        let deadline = at + Duration::from_secs(10);
        let mut join =
            |c: &mut MetadataCohort<_, _>| c.join(&k, at, deadline, 2, &mut wakes).unwrap();
        let (a, b) = (join(&mut c), join(&mut c));
        let mut wakes = Vec::new();
        let Ok(Step::Lead(started)) = c.poll(&k, a, at, 2, 0, &mut wakes) else {
            panic!("lead");
        };
        assert_eq!(c.poll(&k, b, at, 2, 1, &mut wakes), Ok(Step::Pending));
        c.retry(&k, started, Error::OriginRejected, &mut wakes)
            .unwrap();
        assert_eq!(
            c.poll(&k, a, at, 2, 0, &mut wakes),
            Ok(Step::Failed(Error::OriginRejected))
        );
        let Ok(Step::Lead(started)) = c.poll(&k, b, at, 2, 1, &mut wakes) else {
            panic!("re-elect");
        };
        c.finish(&k, started, Err("not found"), &mut wakes).unwrap();
        assert_eq!(
            c.poll(&k, b, at, 2, 1, &mut wakes),
            Ok(Step::Ready(Err("not found")))
        );
        assert_eq!(c.waiters(&k, b), 2);
        assert_eq!(c.attached(), 2);
        c.detach(&k, a, &mut wakes);
        c.detach(&k, b, &mut wakes);
        c.detach(&k, b, &mut wakes);
        assert_eq!(c.attached(), 0);
        assert!(c.is_empty());
    }

    #[test]
    fn cohort_and_waiter_bounds() {
        let at = Instant::now();
        let mut c: Cohorts = MetadataCohort::with_limits(1, at);
        let mut wakes = Vec::new();
        let deadline = at + Duration::from_secs(10);
        let k = key(RefreshPurpose::Current);
        let other = key(RefreshPurpose::Pinned(StrongEtag::test_value("other")));
        let mut members = Vec::new();
        for _ in 0..MAX_WAITERS {
            members.push(c.join(&k, at, deadline, 1, &mut wakes).unwrap());
        }
        assert_eq!(
            c.join(&other, at, deadline, 1, &mut wakes),
            Err(Error::Overloaded)
        );
        assert_eq!(
            c.join(&k, at, deadline, 1, &mut wakes),
            Err(Error::Overloaded)
        );
        c.detach(&k, members.pop().unwrap(), &mut wakes);
        assert_eq!(
            c.join(&other, at, deadline, 1, &mut wakes),
            Err(Error::Overloaded)
        );
        assert!(c.join(&k, at, deadline, 1, &mut wakes).is_ok());
    }

    #[test]
    fn retained_targets_are_handed_back() {
        let at = Instant::now();
        let deadline = at + Duration::from_secs(10);
        let mut c: Cohorts = MetadataCohort::with_limits(1, at).retain_retired();
        let mut wakes = Vec::new();
        let k = key(RefreshPurpose::Current);
        let a = c.join(&k, at, deadline, 1, &mut wakes).unwrap();
        let b = c.join(&k, at, deadline, 1, &mut wakes).unwrap();
        assert!(matches!(
            c.poll(&k, a, at, 1, 10, &mut wakes),
            Ok(Step::Lead(_))
        ));
        assert_eq!(c.poll(&k, b, at, 1, 11, &mut wakes), Ok(Step::Pending));
        assert_eq!(c.poll(&k, b, at, 1, 12, &mut wakes), Ok(Step::Pending));
        assert_eq!(c.take_retired(), vec![11]);
        c.detach(&k, b, &mut wakes);
        assert_eq!(c.take_retired(), vec![12]);
        assert!(c.take_retired().is_empty());
    }
}
