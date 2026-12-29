//! Acquisition credits: deadline and attempts.

use crate::read::{Error, Result};
use std::time::Instant;

/// Original acquisition budget, owned by one metadata operation or page acquisition.
/// Retry never rebuilds one from defaults and fanout partitions credits. No Clone: a replacement
/// caller uses its own remaining credits.
/// ```compile_fail
/// use racer_core::read::AcquisitionBudget;
/// fn duplicate(budget: AcquisitionBudget) { let _other = budget.clone(); }
/// ```
pub struct AcquisitionBudget {
    deadline: Instant,
    attempts: u32,
    /// Attempts sent to destinations as remote credits
    /// ([`Self::send_remote`]) and not refunded yet.
    remote_sent: u32,
}
impl AcquisitionBudget {
    pub fn new(deadline: Instant, attempts: u32) -> Self {
        Self {
            deadline,
            attempts,
            remote_sent: 0,
        }
    }

    /// Debit `attempts` that one request carries to its destination as
    /// remote credits. Returns them for the request.
    pub fn send_remote(&mut self, attempts: u32) -> Result<u32> {
        self.attempts = self
            .attempts
            .checked_sub(attempts)
            .ok_or(Error::Unavailable)?;
        self.remote_sent = self.remote_sent.saturating_add(attempts);
        Ok(attempts)
    }

    /// Return remote credits that a verified `StaleMembership` answer shows were never used: the
    /// answering node could not resolve the request's membership, so neither it nor the destination
    /// behind it acted on the request. Never more than was sent, so a refund cannot mint credits;
    /// lost or unverified answers are not refunded.
    pub fn refund_remote(&mut self, attempts: u32) -> Result<()> {
        let sent = self
            .remote_sent
            .checked_sub(attempts)
            .ok_or(Error::InvalidRequest)?;
        let available = self
            .attempts
            .checked_add(attempts)
            .ok_or(Error::InvalidRequest)?;
        self.remote_sent = sent;
        self.attempts = available;
        Ok(())
    }

    /// Pure budget validation/debit. The driver also checks original cancellation
    /// and candidate authority before I/O. Return the tighter original deadline.
    pub fn begin_attempt(&mut self, now: Instant, caller_deadline: Instant) -> Result<Instant> {
        let deadline = self.deadline.min(caller_deadline);
        if now >= deadline {
            return Err(Error::DeadlineExceeded);
        }
        self.attempts = self.attempts.checked_sub(1).ok_or(Error::Unavailable)?;
        Ok(deadline)
    }

    pub fn deadline(&self) -> Instant {
        self.deadline
    }
    pub fn remaining_attempts(&self) -> u32 {
        self.attempts
    }

    /// Consume an owned child's unused credits exactly once. Do not reconstruct a
    /// default budget or refund uncertain work after a lost remote response.
    pub fn reunite(&mut self, child: Self) -> Result<()> {
        self.attempts = self
            .attempts
            .checked_add(child.attempts)
            .ok_or(Error::InvalidRequest)?;
        self.deadline = self.deadline.min(child.deadline);
        Ok(())
    }

    /// Move credits into an independently owned worker/range child. Failure is
    /// atomic; neither fanout nor a worker transfer can mint original credits.
    pub fn partition(&mut self, attempts: u32) -> Result<Self> {
        self.attempts = self
            .attempts
            .checked_sub(attempts)
            .ok_or(Error::Unavailable)?;
        Ok(Self::new(self.deadline, attempts))
    }

    pub fn transfer(&mut self) -> Self {
        Self {
            deadline: self.deadline,
            attempts: std::mem::take(&mut self.attempts),
            remote_sent: std::mem::take(&mut self.remote_sent),
        }
    }

    /// Atomically debit a peer exchange's attempt before I/O.
    pub fn begin_peer_attempt(
        &mut self,
        now: Instant,
        caller_deadline: Instant,
    ) -> Result<Instant> {
        let deadline = self.deadline.min(caller_deadline);
        if now >= deadline {
            return Err(Error::DeadlineExceeded);
        }
        if self.attempts == 0 {
            return Err(Error::Unavailable);
        }
        self.attempts -= 1;
        Ok(deadline)
    }
}

/// Inherit a direct peer's remaining attempts without extending its deadline.
/// `scope_deadline` is the local request deadline; the caller checks cancellation.
pub fn inherited_budget(
    scope_deadline: Instant,
    route_deadline: Instant,
    remaining_attempts: u32,
) -> Result<AcquisitionBudget> {
    Ok(AcquisitionBudget::new(
        scope_deadline.min(route_deadline),
        remaining_attempts,
    ))
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)] // Tests build instants to feed the API.
mod budget_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn remote_credits_refund_only_what_was_sent() {
        let now = Instant::now();
        let mut budget = AcquisitionBudget::new(now + Duration::from_secs(5), 8);
        assert_eq!(budget.send_remote(3), Ok(3));
        assert_eq!(budget.remaining_attempts(), 5);
        assert_eq!(budget.refund_remote(4), Err(Error::InvalidRequest));
        assert_eq!(budget.remaining_attempts(), 5);
        assert_eq!(budget.refund_remote(3), Ok(()));
        assert_eq!(budget.remaining_attempts(), 8);
        // Refunded once: never again.
        assert_eq!(budget.refund_remote(1), Err(Error::InvalidRequest));
        assert_eq!(budget.send_remote(9), Err(Error::Unavailable));
        assert_eq!(budget.remaining_attempts(), 8);
        // A partitioned child refunds into itself, then reunites.
        let mut child = budget.partition(4).unwrap();
        assert_eq!(child.send_remote(3), Ok(3));
        child.refund_remote(2).unwrap();
        budget.reunite(child).unwrap();
        assert_eq!(budget.remaining_attempts(), 7);
        assert_eq!(budget.refund_remote(1), Err(Error::InvalidRequest));
    }

    #[test]
    fn begin_attempt_debits_and_respects_tighter_deadline() {
        let now = Instant::now();
        let mut budget = AcquisitionBudget::new(now + Duration::from_secs(5), 1);
        let deadline: Instant = budget
            .begin_attempt(now, now + Duration::from_secs(1))
            .unwrap();
        assert_eq!(deadline, now + Duration::from_secs(1));
        assert_eq!(budget.remaining_attempts(), 0);
        assert_eq!(
            budget.begin_attempt(now, now + Duration::from_secs(1)),
            Err(Error::Unavailable)
        );
        assert_eq!(
            budget.begin_attempt(now + Duration::from_secs(5), now + Duration::from_secs(9)),
            Err(Error::DeadlineExceeded)
        );
    }

    #[test]
    fn partition_and_reunite_conserve_credits() {
        let now = Instant::now();
        let mut parent = AcquisitionBudget::new(now, 4);
        let child = parent.partition(3).unwrap();
        assert_eq!(parent.remaining_attempts(), 1);
        assert!(matches!(parent.partition(2), Err(Error::Unavailable)));
        parent.reunite(child).unwrap();
        assert_eq!(parent.remaining_attempts(), 4);
        let moved = parent.transfer();
        assert_eq!(parent.remaining_attempts(), 0);
        assert_eq!(moved.remaining_attempts(), 4);
    }

    #[test]
    fn peer_attempt_is_atomic() {
        let now = Instant::now();
        let later = now + Duration::from_secs(1);
        let mut budget = AcquisitionBudget::new(later, 1);
        assert_eq!(budget.begin_peer_attempt(now, later), Ok(later));
        assert_eq!(budget.remaining_attempts(), 0);
        assert_eq!(
            budget.begin_peer_attempt(now, later),
            Err(Error::Unavailable)
        );
        assert_eq!(
            budget.begin_peer_attempt(later, later),
            Err(Error::DeadlineExceeded)
        );
    }

    #[test]
    fn inherited_budget_bounds() {
        let now = Instant::now();
        let soon = now + Duration::from_secs(1);
        let later = now + Duration::from_secs(9);
        let budget = inherited_budget(later, soon, 2).unwrap();
        assert_eq!(budget.deadline(), soon);
        assert_eq!(budget.remaining_attempts(), 2);
        let budget = inherited_budget(soon, later, 3).unwrap();
        assert_eq!(budget.deadline(), soon);
        assert_eq!(budget.remaining_attempts(), 3);
    }
}

// Overflow fan-out for hot pages. An owner streaming [`hot_page_bodies`] bodies sheds further
// readers ([`shed_hot_page`]), except its pool mates and the other owners.

/// Queued egress of one page, in bytes, an owner writes before it may shed further readers of that
/// page with `Overloaded` (see [`shed_hot_page`] and [`hot_page_bodies`]). In bytes so the rule
/// means the same backlog (about 27 ms at 10 Gbit/s) for any page size.
pub const HOT_PAGE_QUEUE_BYTES: u64 = 32 << 20;

/// Fewest concurrent bodies of one page before an owner may shed, whatever the page size.
pub const HOT_PAGE_MIN_BODIES: usize = 2;

/// Concurrent bodies of one `page_bytes` page an owner writes before it may shed:
/// [`HOT_PAGE_QUEUE_BYTES`] of that page, at least [`HOT_PAGE_MIN_BODIES`]. 32 for 1 MiB pages, 2
/// for 16 MiB.
pub const fn hot_page_bodies(page_bytes: u64) -> usize {
    let bodies = HOT_PAGE_QUEUE_BYTES / if page_bytes == 0 { 1 } else { page_bytes };
    if bodies < HOT_PAGE_MIN_BODIES as u64 {
        HOT_PAGE_MIN_BODIES
    } else if bodies > u32::MAX as u64 {
        u32::MAX as usize
    } else {
        bodies as usize
    }
}

/// Whether `local` sheds `requester`'s request for a page it is already writing to at least
/// `threshold` requesters ([`hot_page_bodies`]), when that page is at least half of the `all`
/// bodies it is writing. Only one of the first three ranked `owners` sheds, and never sheds
/// another owner. An `exempt` requester (evaluated last) is shed only once `streaming` reaches
/// the `exempt_cap` of `limits`; every requester shares a full-mesh pool with the owner.
pub fn shed_hot_page<N: PartialEq>(
    owners: &[N],
    local: &N,
    requester: &N,
    exempt: impl FnOnce() -> bool,
    streaming: usize,
    all: usize,
    limits: HotPageLimits,
) -> bool {
    let HotPageLimits {
        threshold,
        exempt_cap,
    } = limits;
    let owners = &owners[..owners.len().min(3)];
    streaming >= threshold.max(1)
        && streaming * 2 >= all
        && owners.contains(local)
        && !owners.contains(requester)
        && (streaming >= exempt_cap || !exempt())
}

/// When an owner sheds requesters of a hot page ([`shed_hot_page`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HotPageLimits {
    /// Bodies of the page being written before any requester is shed ([`hot_page_bodies`]).
    pub threshold: usize,
    /// Bodies of the page being written before `exempt` requesters are shed too.
    pub exempt_cap: usize,
}

impl HotPageLimits {
    /// Full mesh: pool mates are shed past [`hot_page_exempt_bodies`].
    pub const fn mesh(threshold: usize) -> Self {
        Self {
            threshold,
            exempt_cap: hot_page_exempt_bodies(threshold),
        }
    }
}

/// Most bodies of one page an owner writes before it sheds its pool mates too: `threshold` plus
/// [`HOT_PAGE_EXEMPT_BODIES`].
pub const fn hot_page_exempt_bodies(threshold: usize) -> usize {
    threshold.saturating_add(HOT_PAGE_EXEMPT_BODIES)
}

/// Extra bodies of a hot page an owner writes to its pool mates past the shed threshold.
pub const HOT_PAGE_EXEMPT_BODIES: usize = HOT_PAGE_MIN_BODIES;

#[cfg(test)]
mod fanout_tests {
    use super::*;
    #[test]
    fn owners_shed_only_non_pool_requesters_of_a_dominant_hot_page() {
        let shed = |owners: &[u8], requester, pool_mate, streaming, all, n| {
            shed_hot_page(
                owners,
                &0,
                &requester,
                || pool_mate,
                streaming,
                all,
                HotPageLimits::mesh(n),
            )
        };
        for n in [hot_page_bodies(1 << 20), hot_page_bodies(16 << 20)] {
            assert!(!shed(&[0, 1, 2], 9, false, n - 1, n - 1, n));
            assert!(shed(&[0, 1, 2], 9, false, n, n, n));
            assert!(shed(&[1, 0, 2], 9, false, n, 2 * n, n));
            // A page that is not most of the owner's queue is not shed.
            assert!(!shed(&[0, 1, 2], 9, false, n, 2 * n + 1, n));
            // Owners and pool mates are exempt.
            assert!(!shed(&[0, 1, 2], 2, false, n, n, n));
            assert!(!shed(&[0, 1, 2], 9, true, n, n, n));
            // Non-owners, including ranks past the first three, never shed.
            assert!(!shed(&[1, 2, 3], 9, false, n, n, n));
            assert!(!shed(&[1, 2, 3, 0], 9, false, n, n, n));
            // A requester ranked past the first three is not an owner.
            assert!(shed(&[0, 1, 2, 9], 9, false, n, n, n));
        }
        // A zero threshold still needs one body in flight.
        assert!(!shed(&[0], 9, false, 0, 0, 0));
    }

    #[test]
    fn pool_mates_are_shed_past_the_exempt_cap_but_owners_never_are() {
        let n = hot_page_bodies(1 << 20);
        let cap = hot_page_exempt_bodies(n);
        assert_eq!(cap, n + HOT_PAGE_EXEMPT_BODIES);
        let shed = |requester, exempt, streaming| {
            shed_hot_page(
                &[0, 1, 2],
                &0,
                &requester,
                || exempt,
                streaming,
                streaming,
                HotPageLimits::mesh(n),
            )
        };
        // Pool mates keep room past the threshold, up to the cap.
        assert!(!shed(9, true, n));
        assert!(!shed(9, true, cap - 1));
        assert!(shed(9, true, cap));
        assert!(shed(9, true, cap * 4));
        // Plain readers still shed at the threshold.
        assert!(shed(9, false, n));
        // Other owners are never shed, so owners always reach each other.
        assert!(!shed(1, true, cap * 4));
        assert!(!shed(2, false, cap * 4));
        // The cap never sheds below the threshold.
        let limits = HotPageLimits {
            threshold: n,
            exempt_cap: 0,
        };
        let low = shed_hot_page(&[0, 1], &0, &9, || true, n - 1, n - 1, limits);
        assert!(!low);
        assert_eq!(hot_page_exempt_bodies(usize::MAX), usize::MAX);
    }

    #[test]
    fn hot_page_threshold_is_the_same_backlog_in_bytes() {
        assert_eq!(hot_page_bodies(1 << 20), 32);
        assert_eq!(hot_page_bodies(16 << 20), 2);
        assert_eq!(hot_page_bodies(8 << 20), 4);
        // Huge pages never go below the floor; tiny and zero pages saturate.
        assert_eq!(hot_page_bodies(1 << 30), HOT_PAGE_MIN_BODIES);
        assert_eq!(hot_page_bodies(1), (32 << 20) as usize);
        assert_eq!(hot_page_bodies(0), (32 << 20) as usize);
        // Within the floor, the queued bytes never exceed the byte budget by more than one page.
        for shift in 10..=26 {
            let page = 1u64 << shift;
            let bodies = hot_page_bodies(page) as u64;
            assert!(bodies * page <= HOT_PAGE_QUEUE_BYTES.max(page * HOT_PAGE_MIN_BODIES as u64));
        }
    }
}
