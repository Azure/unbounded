//! Acquisition credits: deadline, attempts, and route links.

use crate::read::{Error, Result};
use racer_wire::control::NodeId;
use racer_wire::object::model::{ObjectId, PageNumber};
use std::time::Instant;

/// Original acquisition budget, owned by one metadata/bootstrap operation or page acquisition.
/// Retry never rebuilds one from defaults; fanout partitions credits, and route attempts charge
/// actual forwarded links. No Clone: a replacement caller uses its own remaining credits.
/// ```compile_fail
/// use racer_core::read::AcquisitionBudget;
/// fn duplicate(budget: AcquisitionBudget) { let _other = budget.clone(); }
/// ```
pub struct AcquisitionBudget {
    deadline: Instant,
    attempts: u32,
    links: u8,
    charged_links: u16,
    failed_route: bool,
    /// Attempts sent to destinations as remote credits
    /// ([`Self::send_remote`]) and not refunded yet.
    remote_sent: u32,
}
impl AcquisitionBudget {
    pub fn new(deadline: Instant, attempts: u32, links: u8) -> Self {
        Self {
            deadline,
            attempts,
            links,
            charged_links: 0,
            failed_route: false,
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

    pub fn charge_links(&mut self, links: u8) -> Result<()> {
        self.links = self
            .links
            .checked_sub(links)
            .ok_or(Error::HopBudgetExhausted)?;
        self.charged_links = self.charged_links.saturating_add(u16::from(links));
        Ok(())
    }

    /// Reconcile unused links only after a verified completed route. Refunds
    /// cannot exceed prior debits; failed exchanges must retain their full debit.
    pub fn refund_links(&mut self, links: u8) -> Result<()> {
        let charged = self
            .charged_links
            .checked_sub(u16::from(links))
            .ok_or(Error::InvalidRequest)?;
        let available = self.links.checked_add(links).ok_or(Error::InvalidRequest)?;
        self.charged_links = charged;
        self.links = available;
        Ok(())
    }

    pub fn deadline(&self) -> Instant {
        self.deadline
    }
    pub fn remaining_attempts(&self) -> u32 {
        self.attempts
    }
    pub fn remaining_links(&self) -> u8 {
        self.links
    }

    /// Both normal and failure ceilings draw from credits allocated by ingress.
    /// Observing failure changes the per-attempt ceiling, never adds credits.
    pub fn route_links(&self) -> u8 {
        self.links.min(if self.failed_route { 8 } else { 4 })
    }
    /// Whether a route failure was noted ([`Self::note_route_failure`]).
    pub fn route_failed(&self) -> bool {
        self.failed_route
    }
    pub fn note_route_failure(&mut self) {
        self.failed_route = true;
    }

    /// Consume an owned child's unused credits exactly once. Do not reconstruct a
    /// default budget or refund uncertain work after a lost remote response.
    pub fn reunite(&mut self, child: Self) -> Result<()> {
        let attempts = self
            .attempts
            .checked_add(child.attempts)
            .ok_or(Error::InvalidRequest)?;
        let links = self
            .links
            .checked_add(child.links)
            .ok_or(Error::InvalidRequest)?;
        self.deadline = self.deadline.min(child.deadline);
        self.attempts = attempts;
        self.links = links;
        self.failed_route |= child.failed_route;
        Ok(())
    }

    /// Move credits into an independently owned worker/range child. Failure is
    /// atomic; neither fanout nor a worker transfer can mint original credits.
    pub fn partition(&mut self, attempts: u32, links: u8) -> Result<Self> {
        let remaining_attempts = self
            .attempts
            .checked_sub(attempts)
            .ok_or(Error::Unavailable)?;
        let remaining_links = self
            .links
            .checked_sub(links)
            .ok_or(Error::HopBudgetExhausted)?;
        self.attempts = remaining_attempts;
        self.links = remaining_links;
        let mut child = Self::new(self.deadline, attempts, links);
        child.failed_route = self.failed_route;
        Ok(child)
    }

    pub fn transfer(&mut self) -> Self {
        let attempts = std::mem::take(&mut self.attempts);
        let links = std::mem::take(&mut self.links);
        Self {
            deadline: self.deadline,
            attempts,
            links,
            charged_links: std::mem::take(&mut self.charged_links),
            failed_route: self.failed_route,
            remote_sent: std::mem::take(&mut self.remote_sent),
        }
    }

    /// Atomically debit a peer route's attempt and all forwarded links before I/O.
    pub fn begin_peer_attempt(
        &mut self,
        now: Instant,
        caller_deadline: Instant,
        links: u8,
    ) -> Result<Instant> {
        if links == 0 {
            return Err(Error::InvalidRequest);
        }
        let deadline = self.deadline.min(caller_deadline);
        if now >= deadline {
            return Err(Error::DeadlineExceeded);
        }
        if self.attempts == 0 {
            return Err(Error::Unavailable);
        }
        let remaining = self
            .links
            .checked_sub(links)
            .ok_or(Error::HopBudgetExhausted)?;
        self.attempts -= 1;
        self.links = remaining;
        self.charged_links = self.charged_links.saturating_add(u16::from(links));
        Ok(deadline)
    }
}

/// Links a verified `StaleMembership` answer shows were never used: the answering node could not
/// resolve the request's membership, so it neither served the request nor forwarded it, and every
/// link past the `hops` the request travelled to it (`forwarders + 1` on the verified answer) was
/// left unspent ([`AcquisitionBudget::refund_links`]), never more than was charged.
pub fn stale_unused_links(charged: u8, hops: usize) -> u8 {
    charged.saturating_sub(u8::try_from(hops).unwrap_or(u8::MAX))
}

/// Maximum links any route budget may carry (see "Route budget" in
/// `designs/racer-core-simulation.md`).
pub(crate) const MAX_ROUTE_LINKS: u8 = 8;

/// Links per attempt before any route failure has been observed.
pub const NORMAL_ROUTE_LINKS: u8 = 4;

/// Inherit a forwarded peer's remaining route allowance without extending its deadline.
/// `scope_deadline` is the local request deadline; the caller checks cancellation.
pub fn inherited_budget(
    scope_deadline: Instant,
    route_deadline: Instant,
    remaining_attempts: u32,
    remaining_links: u8,
    visited: usize,
) -> Result<AcquisitionBudget> {
    if remaining_links > MAX_ROUTE_LINKS || remaining_links == 0 || visited == 0 {
        return Err(Error::HopBudgetExhausted);
    }
    let mut budget = AcquisitionBudget::new(
        scope_deadline.min(route_deadline),
        remaining_attempts,
        remaining_links
            .checked_sub(1)
            .ok_or(Error::HopBudgetExhausted)?,
    );
    if remaining_links > NORMAL_ROUTE_LINKS {
        budget.note_route_failure();
    }
    Ok(budget)
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)] // Tests build instants to feed the API.
mod budget_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn stale_answers_refund_only_the_links_past_the_answerer() {
        assert_eq!(stale_unused_links(8, 1), 7);
        assert_eq!(stale_unused_links(4, 3), 1);
        assert_eq!(stale_unused_links(4, 4), 0);
        assert_eq!(stale_unused_links(4, 9), 0);
        assert_eq!(stale_unused_links(4, 1_000), 0);
        let mut budget = AcquisitionBudget::new(Instant::now() + Duration::from_secs(1), 2, 16);
        budget
            .begin_peer_attempt(Instant::now(), budget.deadline(), 8)
            .unwrap();
        budget.refund_links(stale_unused_links(8, 2)).unwrap();
        assert_eq!(budget.remaining_links(), 14);
        // The links that carried the request stay spent: no second refund.
        assert!(budget.refund_links(3).is_err());
    }

    #[test]
    fn remote_credits_refund_only_what_was_sent() {
        let now = Instant::now();
        let mut budget = AcquisitionBudget::new(now + Duration::from_secs(5), 8, 16);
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
        let mut child = budget.partition(4, 4).unwrap();
        assert_eq!(child.send_remote(3), Ok(3));
        child.refund_remote(2).unwrap();
        budget.reunite(child).unwrap();
        assert_eq!(budget.remaining_attempts(), 7);
        assert_eq!(budget.refund_remote(1), Err(Error::InvalidRequest));
    }

    #[test]
    fn begin_attempt_debits_and_respects_tighter_deadline() {
        let now = Instant::now();
        let mut budget = AcquisitionBudget::new(now + Duration::from_secs(5), 1, 8);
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
    fn links_charge_refund_and_never_mint() {
        let now = Instant::now();
        let mut budget = AcquisitionBudget::new(now, 3, 8);
        budget.charge_links(3).unwrap();
        assert_eq!(budget.remaining_links(), 5);
        assert_eq!(budget.refund_links(4), Err(Error::InvalidRequest));
        budget.refund_links(3).unwrap();
        assert_eq!(budget.remaining_links(), 8);
        assert_eq!(budget.charge_links(9), Err(Error::HopBudgetExhausted));
        assert_eq!(budget.route_links(), 4);
        budget.note_route_failure();
        assert_eq!(budget.route_links(), 8);
    }

    #[test]
    fn partition_and_reunite_conserve_credits() {
        let now = Instant::now();
        let mut parent = AcquisitionBudget::new(now, 4, 8);
        let child = parent.partition(3, 5).unwrap();
        assert_eq!(
            (parent.remaining_attempts(), parent.remaining_links()),
            (1, 3)
        );
        assert!(matches!(parent.partition(2, 0), Err(Error::Unavailable)));
        assert!(matches!(
            parent.partition(0, 4),
            Err(Error::HopBudgetExhausted)
        ));
        parent.reunite(child).unwrap();
        assert_eq!(
            (parent.remaining_attempts(), parent.remaining_links()),
            (4, 8)
        );
        let moved = parent.transfer();
        assert_eq!(
            (parent.remaining_attempts(), parent.remaining_links()),
            (0, 0)
        );
        assert_eq!(
            (moved.remaining_attempts(), moved.remaining_links()),
            (4, 8)
        );
    }

    #[test]
    fn peer_attempt_is_atomic() {
        let now = Instant::now();
        let later = now + Duration::from_secs(1);
        let mut budget = AcquisitionBudget::new(later, 1, 2);
        assert_eq!(
            budget.begin_peer_attempt(now, later, 0),
            Err(Error::InvalidRequest)
        );
        assert_eq!(
            budget.begin_peer_attempt(now, later, 3),
            Err(Error::HopBudgetExhausted)
        );
        assert_eq!(
            (budget.remaining_attempts(), budget.remaining_links()),
            (1, 2)
        );
        assert_eq!(budget.begin_peer_attempt(now, later, 2), Ok(later));
        assert_eq!(
            budget.begin_peer_attempt(now, later, 1),
            Err(Error::Unavailable)
        );
    }

    #[test]
    fn inherited_budget_bounds() {
        let now = Instant::now();
        let soon = now + Duration::from_secs(1);
        let later = now + Duration::from_secs(9);
        for (links, visited, ok) in [
            (0, 1, false),
            (9, 1, false),
            (3, 0, false),
            (1, 1, true),
            (8, 1, true),
        ] {
            assert_eq!(
                inherited_budget(later, soon, 2, links, visited).is_ok(),
                ok,
                "{links} {visited}"
            );
        }
        let budget = inherited_budget(later, soon, 2, 5, 1).unwrap();
        assert_eq!(budget.deadline(), soon);
        assert_eq!(budget.remaining_links(), 4);
        assert_eq!(budget.route_links(), 4);
        let budget = inherited_budget(soon, later, 2, 4, 1).unwrap();
        assert_eq!(budget.deadline(), soon);
        assert_eq!(budget.route_links(), 3);
    }
}

// Overflow fan-out for hot pages. An owner streaming [`hot_page_bodies`] bodies sheds further
// readers ([`shed_hot_page`]), except its column mates in the page's pool and the other owners; a
// shed non-owner asks its mesh helper ([`mesh_helper`], [`crate::read::walk::WalkConfig::helper`]):
// the middle node of its primary path to the owner, a column mate of the owner. A helper probe
// spends its own grant of [`HELPER_ATTEMPTS`], never the walk's, and only walks starting with
// [`HELPER_MIN_ATTEMPTS`] may ask one, so requests never chain. Helpers are non-owners, so they
// never reach origin.

/// Attempts of a helper probe's own grant (`walk::helper_grant`): the exchange plus the helper's
/// own walk of the owners.
pub const HELPER_ATTEMPTS: u32 = 4;

/// Links of a helper probe's own grant (a full failure-routing envelope).
pub const HELPER_LINKS: u8 = 8;

/// A walk may ask a helper only if it starts with at least this many attempts. Larger than
/// [`HELPER_ATTEMPTS`], so a helper never asks another helper.
pub const HELPER_MIN_ATTEMPTS: u32 = HELPER_ATTEMPTS + 1;

const _: () = assert!(HELPER_MIN_ATTEMPTS > HELPER_ATTEMPTS);

/// FNV-1a: stable across processes and builds, unlike `DefaultHasher`, so
/// every node picks the same helpers for a page.
fn fnv(parts: &[&[u8]]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for part in parts {
        for byte in (part.len() as u64).to_le_bytes().iter().chain(part.iter()) {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    // Finalize (splitmix64) so the low bits used for `%` are well mixed.
    let mut z = hash.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Queued egress of one page, in bytes, an owner writes before it may shed further readers of that
/// page with `Overloaded` (see [`shed_hot_page`] and [`hot_page_bodies`]). In bytes so the rule
/// means the same backlog (about 27 ms at 10 Gbit/s) for any page size.
pub const HOT_PAGE_QUEUE_BYTES: u64 = 32 << 20;

/// Fewest concurrent bodies of one page before an owner may shed, whatever the page size: below
/// this a shed reader's extra helper hop costs more than waiting behind the other bodies.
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
/// bodies it is writing (otherwise moving readers to helpers only adds a relayed hop). Only one
/// of the first three ranked `owners` sheds, and never sheds another owner. An `exempt` requester
/// (evaluated last) is shed only once `streaming` reaches the `exempt_cap` of `limits`. With mesh
/// helpers ([`HotPageLimits::mesh`]), `exempt` is true for `local`'s column mates in the page's
/// pool, so owner fan-in for one page is at most [`hot_page_exempt_bodies`] plus the other
/// owners, whatever the column size.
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
    /// Mesh v2: column mates are shed past [`hot_page_exempt_bodies`].
    pub const fn mesh(threshold: usize) -> Self {
        Self {
            threshold,
            exempt_cap: hot_page_exempt_bodies(threshold),
        }
    }

}

/// Most bodies of one page an owner writes before it sheds its column mates too (the `exempt_cap`
/// of [`shed_hot_page`] under mesh helpers): `threshold` plus [`HOT_PAGE_EXEMPT_BODIES`]. Without
/// a cap the whole column (up to `3T / 2` nodes) may stream from the owner at once.
pub const fn hot_page_exempt_bodies(threshold: usize) -> usize {
    threshold.saturating_add(HOT_PAGE_EXEMPT_BODIES)
}

/// Extra bodies of a hot page an owner writes to its column mates (the helpers shed readers ask)
/// past the shed threshold. Small, so owner fan-in stays near the threshold; nonzero, so helpers
/// keep a little room when plain readers fill it.
pub const HOT_PAGE_EXEMPT_BODIES: usize = HOT_PAGE_MIN_BODIES;

/// The helper a shed reader asks: for the first of the (at most three) ranked `owners`, starting
/// at index `start` (modulo their count) and wrapping, whose `helper_of(owner)` exists and is not
/// `excluded`, that helper. `helper_of` is the middle node of the reader's primary mesh path to the
/// owner (`delegate(reader, column(owner))`), so it is a column mate of the owner and a direct
/// neighbor of the reader. `excluded` must be true for the reader and the page's owners. `None`
/// when the reader shares a column with every owner, or no helper is eligible: the reader then has
/// no helper to ask. Callers pass [`helper_start`] so readers spread over every owner's column.
pub fn mesh_helper<N>(
    owners: &[N],
    start: usize,
    helper_of: impl Fn(&N) -> Option<N>,
    excluded: impl Fn(&N) -> bool,
) -> Option<N> {
    let owners = &owners[..owners.len().min(3)];
    let start = start.checked_rem(owners.len()).unwrap_or(0);
    owners[start..]
        .iter()
        .chain(&owners[..start])
        .filter_map(helper_of)
        .find(|helper| !excluded(helper))
}

/// Where a reader starts in the ranked owners when it picks its [`mesh_helper`]: a stable hash of
/// its node id, so shed readers spread evenly over the owners' columns instead of all feeding
/// from rank 0's column.
pub fn helper_start(reader: &[u8]) -> usize {
    (fnv(&[b"racer/mesh-helper", reader]) % 3) as usize
}

#[cfg(test)]
mod fanout_tests {
    use super::*;
    use racer_wire::control::CacheId;
    use racer_wire::object::model::CacheKey;

    fn object() -> ObjectId {
        ObjectId {
            cache: CacheId("cache".into()),
            key: CacheKey([7; 32]),
        }
    }




    #[test]
    fn mesh_helper_is_the_first_eligible_owner_delegate() {
        // Reader 9; owner 1 shares its column (no helper), owner 2's delegate is 20.
        let delegate = |owner: &u32| match owner {
            1 => None,
            2 => Some(20),
            3 => Some(30),
            4 => Some(40),
            _ => unreachable!("only the first three owners are asked"),
        };
        let excluded = |node: &u32| [9, 1, 2, 3].contains(node);
        assert_eq!(mesh_helper(&[1, 2, 3, 4], 0, delegate, excluded), Some(20));
        // A delegate that is itself an owner or the reader is skipped.
        let delegate = |owner: &u32| Some(if *owner == 2 { 3 } else { 9 });
        assert_eq!(mesh_helper(&[1, 2, 3], 1, delegate, excluded), None);
        // Sharing a column with every owner: no helper.
        assert_eq!(mesh_helper(&[1, 2, 3], 2, |_| None, excluded), None::<u32>);
        assert_eq!(mesh_helper(&[], 7, |_: &u32| Some(5), |_| false), None);
    }

    #[test]
    fn mesh_helper_starts_at_the_reader_offset_and_wraps() {
        let delegate = |owner: &u32| Some(owner * 10);
        let none = |_: &u32| false;
        assert_eq!(mesh_helper(&[1, 2, 3], 0, delegate, none), Some(10));
        assert_eq!(mesh_helper(&[1, 2, 3], 1, delegate, none), Some(20));
        assert_eq!(mesh_helper(&[1, 2, 3], 2, delegate, none), Some(30));
        // Offsets wrap modulo the first three owners; a fourth is never asked.
        assert_eq!(mesh_helper(&[1, 2, 3, 4], 3, delegate, none), Some(10));
        assert_eq!(mesh_helper(&[1, 2], 5, delegate, none), Some(20));
        // Past an ineligible start owner, the next ones are tried, wrapping to the first.
        let excluded = |node: &u32| *node == 30;
        assert_eq!(mesh_helper(&[1, 2, 3], 2, delegate, excluded), Some(10));
    }

    #[test]
    fn helper_start_spreads_readers_over_the_owners() {
        let mut counts = [0usize; 3];
        for reader in 0u32..3_000 {
            let start = helper_start(&reader.to_be_bytes());
            assert_eq!(start, helper_start(&reader.to_be_bytes()), "stable");
            counts[start] += 1;
        }
        assert!(
            counts.iter().all(|c| (800..1_200).contains(c)),
            "{counts:?}"
        );
    }

    #[test]
    fn owners_shed_only_non_exempt_requesters_of_a_dominant_hot_page() {
        let shed = |owners: &[u8], requester, helper, streaming, all, n| {
            shed_hot_page(
                owners,
                &0,
                &requester,
                || helper,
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
            // Owners and helpers are exempt.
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
    fn exempt_requesters_are_shed_past_the_exempt_cap_but_owners_never_are() {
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
        // Column mates keep room past the threshold, up to the cap.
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
