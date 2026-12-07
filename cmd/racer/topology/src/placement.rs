//! Picks which members own a key, using weighted rendezvous hashing.

use crate::{Member, Membership, hash};

use sha2::Digest;

use std::future::Future;

/// Most owners returned for one key.
pub const REPLICAS: usize = 3;

/// Exact ranks retained for one slot: the [`REPLICAS`] owners plus the best
/// members ranked below them ([`Placement::demoted`]).
pub const RANKED_DEPTH: usize = REPLICAS + 2;

/// Scores retained for one slot: the exact ranks plus a tail used for
/// ownership hints. On-demand scoring computes the same ordered prefix as a
/// full ranking.
pub const RETAINED_DEPTH: usize = 12;

/// Number of hash bits used to pick a key's slot.
pub const SLOT_BITS: u32 = 20;

/// Number of slots. Keys in the same slot get the same owners.
pub const SLOT_COUNT: u32 = 1 << SLOT_BITS;

/// Picks owners for keys with weighted rendezvous hashing.
///
/// Scores are computed on demand. Pools are capped at
/// [`crate::FULL_MESH_MAX`] members, so a lookup scores at most that many
/// members and keeps no cross-request cache.
///
/// Not thread-safe. Give each worker its own `Placement`.
#[derive(Clone, Copy, Debug, Default)]
pub struct Placement;

/// The best [`RETAINED_DEPTH`] scores for one slot.
pub struct Ranking {
    /// Next member to score. Equals the member count when done.
    cursor: usize,

    /// Up to [`RETAINED_DEPTH`] best scores, best first.
    best: Vec<Score>,
}

impl Default for Ranking {
    fn default() -> Self {
        Self {
            cursor: 0,
            best: Vec::with_capacity(RETAINED_DEPTH),
        }
    }
}

/// One member's score for one slot. Lower is better.
#[derive(Clone, Copy)]
struct Score {
    /// Member position. Also breaks ties. `u32` keeps a score at 16 bytes.
    node: u32,

    /// Random cost from the hash, before dividing by the weight.
    cost: u64,

    /// Member weight.
    shares: u32,
}

impl Score {
    /// Compare cost divided by weight, exactly, using integer math. Ties go to
    /// the lower position, which is the lower ID.
    fn compare(&self, other: &Self) -> std::cmp::Ordering {
        (u128::from(self.cost) * u128::from(other.shares))
            .cmp(&(u128::from(other.cost) * u128::from(self.shares)))
            .then(self.node.cmp(&other.node))
    }
}

/// Return the slot for a key, in `0..SLOT_COUNT`.
///
/// The key can be any bytes. Use the same [`Member`] type as the membership
/// you rank with. This function does not check [`Member::DOMAIN`];
/// [`Membership::new`] does.
#[must_use]
pub fn slot<M: Member>(key: &[u8]) -> u32 {
    let mut digest = hash::domain::<M>(b"/slot/v1\0");
    digest.update(key);
    let digest = hash::finish(digest);
    u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]) >> (u32::BITS - SLOT_BITS)
}

/// Return -log2((sample + 1) / 2^64) as a Q32.32 fixed-point number.
/// It uses only integer math, so every platform gets the same answer.
fn exponential_cost(sample: u64) -> u64 {
    let value = u128::from(sample) + 1;
    let exponent = value.ilog2();
    if exponent == 64 {
        return 1;
    }
    let mut normalized = value << (63 - exponent);
    let mut fraction = 0u64;
    for bit in (0..32).rev() {
        normalized = (normalized * normalized) >> 63;
        if normalized >= (1u128 << 64) {
            normalized >>= 1;
            fraction |= 1u64 << bit;
        }
    }
    ((64 - u64::from(exponent)) << 32) - fraction
}

impl Ranking {
    /// Score one member for a slot.
    fn score<M: Member>(membership: &Membership<M>, slot: u32, index: usize) -> Score {
        let mut digest = hash::domain::<M>(b"/hrw/v1\0");
        digest.update(slot.to_be_bytes());
        hash::bytes(&mut digest, membership.id(index));
        let digest = hash::finish(digest);
        Score {
            node: u32::try_from(index).expect("member positions fit in u32"),
            cost: exponential_cost(u64::from_be_bytes(digest[..8].try_into().unwrap())),
            shares: membership.weight(index).get(),
        }
    }

    /// Add a score, keeping only the best [`RETAINED_DEPTH`].
    fn insert(&mut self, score: Score) {
        let position = self.best.partition_point(|old| old.compare(&score).is_lt());
        if position < RETAINED_DEPTH {
            if self.best.len() == RETAINED_DEPTH {
                self.best.pop();
            }
            self.best.insert(position, score);
        }
    }

    /// Score up to `work` more members, continuing where the last call stopped.
    pub fn advance<M: Member>(&mut self, membership: &Membership<M>, slot: u32, work: usize) {
        let end = self
            .cursor
            .saturating_add(work)
            .min(membership.members().len());
        for index in self.cursor..end {
            let score = Self::score(membership, slot, index);
            self.insert(score);
        }
        self.cursor = end;
    }

    /// Return the owners' member positions, best first.
    #[must_use]
    pub fn candidates(&self) -> Vec<usize> {
        self.best
            .iter()
            .take(REPLICAS)
            .map(|score| score.node as usize)
            .collect()
    }

    /// Return the positions ranked just below the owners, best first.
    #[must_use]
    pub fn demoted(&self) -> Vec<usize> {
        self.best
            .iter()
            .skip(REPLICAS)
            .map(|score| score.node as usize)
            .collect()
    }

    /// True if `matches` accepts one of the owners.
    pub fn is_owner(&self, matches: impl Fn(usize) -> bool) -> bool {
        self.best
            .iter()
            .take(REPLICAS)
            .any(|score| matches(score.node as usize))
    }
}

/// Rendezvous rank of the member at `position` for `key` (0 is the best
/// owner): how many members score better. Scores every member and caches
/// nothing, so it is for diagnostics and tests, not the read path.
#[must_use]
pub fn rank_of<M: Member>(membership: &Membership<M>, key: &[u8], position: usize) -> usize {
    let slot = slot::<M>(key);
    let target = Ranking::score(membership, slot, position);
    (0..membership.members().len())
        .filter(|index| *index != position)
        .filter(|index| {
            Ranking::score(membership, slot, *index)
                .compare(&target)
                .is_lt()
        })
        .count()
}

impl Placement {
    /// Create an on-demand placement scorer.
    ///
    /// `capacity` is ignored. It remains in the signature while callers move
    /// away from cache-sized configuration.
    #[must_use]
    pub fn new(_capacity: usize) -> Self {
        Self
    }

    /// Estimated bytes used, including this `Placement` itself.
    #[must_use]
    pub fn retained_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
    }

    fn ranking<M: Member>(&self, membership: &Membership<M>, key: &[u8]) -> Ranking {
        let mut ranking = Ranking::default();
        ranking.advance(membership, slot::<M>(key), usize::MAX);
        ranking
    }

    /// Return up to [`REPLICAS`] owners for `key`, best first.
    ///
    /// An empty membership returns an empty list.
    #[must_use]
    pub fn rank<M: Member>(&self, membership: &Membership<M>, key: &[u8]) -> Vec<usize> {
        self.ranking(membership, key).candidates()
    }

    /// Return the members ranked just below the owners, best first.
    #[must_use]
    pub fn demoted<M: Member>(&self, membership: &Membership<M>, key: &[u8]) -> Vec<usize> {
        self.ranking(membership, key).demoted()
    }

    /// Completed owners for `key`, computed on demand.
    #[must_use]
    /// Test the first three owners without allocating a candidate list.
    pub fn is_owner<M: Member>(
        &self,
        membership: &Membership<M>,
        key: &[u8],
        matches: impl Fn(usize) -> bool,
    ) -> bool {
        self.ranking(membership, key).is_owner(matches)
    }

    /// Like [`Self::rank`], as an immediately ready future.
    pub fn rank_async<'a, M: Member>(
        &'a self,
        membership: &'a Membership<M>,
        key: &[u8],
    ) -> impl Future<Output = Result<Vec<usize>, crate::Error>> + 'a {
        let ranked = self.rank(membership, key);
        async move { Ok(ranked) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroU32;

    #[derive(Clone, Debug)]
    struct TestMember(String, NonZeroU32);

    impl Member for TestMember {
        const DOMAIN: &'static str = "placement-tests";

        fn id(&self) -> &[u8] {
            self.0.as_bytes()
        }

        fn weight(&self) -> NonZeroU32 {
            self.1
        }
    }

    fn member(index: usize, weight: u32) -> TestMember {
        TestMember(format!("node-{index:06}"), NonZeroU32::new(weight).unwrap())
    }

    fn membership(count: usize) -> Membership<TestMember> {
        Membership::with_pools((0..count).map(|i| member(i, 4)).collect(), Vec::new()).unwrap()
    }

    fn key(value: u64) -> [u8; 8] {
        value.to_be_bytes()
    }

    #[test]
    fn on_demand_ranking_matches_full_scoring() {
        let members = membership(256);
        let placement = Placement::new(1);
        let key = b"owner";
        let slot = slot::<TestMember>(key);
        let mut scoring = Ranking::default();
        scoring.advance(&members, slot, usize::MAX);
        let mut all: Vec<_> = (0..members.members().len())
            .map(|index| Ranking::score(&members, slot, index))
            .collect();
        all.sort_by(Score::compare);
        let order: Vec<_> = all.iter().map(|score| score.node as usize).collect();
        assert_eq!(placement.rank(&members, key), order[..REPLICAS]);
        assert_eq!(
            placement.demoted(&members, key),
            order[REPLICAS..RETAINED_DEPTH]
        );
        assert!(placement.is_owner(&members, key, |index| index == order[0]));
        for (rank, position) in order.iter().enumerate().take(40) {
            assert_eq!(rank_of(&members, key, *position), rank);
        }
    }

    #[test]
    fn small_memberships_list_only_who_exists() {
        let placement = Placement::new(0);
        for count in 0..=4 {
            assert_eq!(
                placement.rank(&membership(count), b"").len(),
                count.min(REPLICAS)
            );
        }
    }

    #[test]
    fn golden_slot_and_weighted_ranking_vectors() {
        let members = Membership::new(
            [1, 3, 6, 4]
                .into_iter()
                .enumerate()
                .map(|(i, w)| member(i, w))
                .collect(),
        )
        .unwrap();
        let placement = Placement::new(3);
        for (page, expected_slot, expected_order) in [
            (0, 325_512, [0, 2, 1]),
            (1, 733_552, [2, 1, 3]),
            (u64::MAX, 922_998, [0, 3, 2]),
        ] {
            assert_eq!(slot::<TestMember>(&key(page)), expected_slot);
            assert_eq!(placement.rank(&members, &key(page)), expected_order);
        }
        for (sample, cost) in [
            (0xe410_9581_2e88_5f6f, 715_971_622),
            (0xc425_1196_ce41_9070, 1_650_232_626),
            (0x9322_018f_0806_e768, 3_431_784_333),
            (0xb379_deab_a20d_903a, 2_200_536_977),
        ] {
            assert_eq!(exponential_cost(sample), cost);
        }
    }

    #[test]
    fn integer_log_edges_and_ties() {
        assert_eq!(exponential_cost(0), 64 << 32);
        assert_eq!(exponential_cost(u64::MAX), 1);
        for exponent in 0..64 {
            assert_eq!(
                exponential_cost((1u64 << exponent) - 1),
                (64 - exponent) << 32
            );
        }
        let a = Score {
            node: 0,
            cost: 12,
            shares: 4,
        };
        let b = Score {
            node: 1,
            cost: 3,
            shares: 1,
        };
        assert!(a.compare(&b).is_lt());
        assert!(
            Score {
                cost: u64::MAX,
                shares: u32::MAX,
                ..a
            }
            .compare(&Score {
                cost: u64::MAX,
                shares: 1,
                ..b
            })
            .is_lt()
        );
    }

    #[test]
    fn weighted_distribution_without_share_expansion() {
        let members =
            Membership::with_pools(vec![member(0, 1), member(1, 3), member(2, 6)], Vec::new())
                .unwrap();
        let mut counts = [0usize; 3];
        for slot in 0..20_000 {
            let mut ranking = Ranking::default();
            ranking.advance(&members, slot, usize::MAX);
            counts[ranking.best[0].node as usize] += 1;
            assert_eq!(ranking.best.len(), 3);
        }
        for (actual, expected) in counts.into_iter().zip([2000, 6000, 12000]) {
            assert!(actual.abs_diff(expected) < 400, "{counts:?}");
        }
        let huge =
            Membership::with_pools(vec![member(0, u32::MAX), member(1, 1)], Vec::new()).unwrap();
        assert_eq!(Placement::new(1).rank(&huge, &key(0))[0], 0);
    }

    #[test]
    fn generic_domain_isolates_slots_and_scores() {
        struct Other(TestMember);

        impl Member for Other {
            const DOMAIN: &'static str = "object-store";

            fn id(&self) -> &[u8] {
                self.0.id()
            }

            fn weight(&self) -> NonZeroU32 {
                self.0.weight()
            }
        }

        let a = membership(30);
        let b =
            Membership::with_pools(a.members().iter().cloned().map(Other).collect(), Vec::new())
                .unwrap();
        assert_ne!(a.identity(), b.identity());
        assert_ne!(
            Membership::<TestMember>::new(vec![]).unwrap().identity(),
            Membership::<Other>::new(vec![]).unwrap().identity()
        );
        assert_ne!(
            slot::<TestMember>(b"opaque\0key"),
            slot::<Other>(b"opaque\0key")
        );
        let placement = Placement::new(4);
        assert_eq!(
            placement.rank(&b, b"opaque\0key"),
            Placement::new(0).rank(&b, b"opaque\0key")
        );
    }
    /// Changing a record after it is frozen does not change results.
    #[test]
    fn scoring_uses_frozen_snapshots_not_live_member_accessors() {
        use std::cell::Cell;

        /// Record whose ID and weight can change.
        struct Mutable {
            id: Cell<&'static [u8]>,
            weight: Cell<NonZeroU32>,
        }

        impl Member for Mutable {
            const DOMAIN: &'static str = "mutable-placement";

            fn id(&self) -> &[u8] {
                self.id.get()
            }

            fn weight(&self) -> NonZeroU32 {
                self.weight.get()
            }
        }

        let members = Membership::new(
            (0..4)
                .map(|index| Mutable {
                    id: Cell::new([b"a", b"b", b"c", b"d"][index].as_slice()),
                    weight: Cell::new(NonZeroU32::new(u32::try_from(index).unwrap() + 1).unwrap()),
                })
                .collect(),
        )
        .unwrap();
        let expected: Vec<_> = (0..20)
            .map(|page| Placement::new(0).rank(&members, &key(page)))
            .collect();
        for value in members.members() {
            value.id.set(b"changed");
            value.weight.set(NonZeroU32::new(u32::MAX).unwrap());
        }
        for (page, expected) in expected.into_iter().enumerate() {
            assert_eq!(
                Placement::new(0).rank(&members, &key(u64::try_from(page).unwrap())),
                expected
            );
        }
    }

    /// On-demand rankings match a plain sort of every score.
    #[test]
    fn randomized_full_scoring_matches_sort_oracle() {
        let mut state = 0x1365_a739_2135_bcedu64;
        let mut draw = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..120 {
            let mut records = Vec::new();
            for index in 0..40 {
                let sample = draw();
                if sample % 3 != 0 {
                    records.push(member(
                        index,
                        u32::try_from((sample >> 32) % 20).unwrap() + 1,
                    ));
                }
            }
            let members = Membership::with_pools(records, Vec::new()).unwrap();
            for page in 0..16u64 {
                let key = key(page);
                let slot = slot::<TestMember>(&key);
                let mut all: Vec<_> = (0..members.members().len())
                    .map(|index| Ranking::score(&members, slot, index))
                    .collect();
                all.sort_by(Score::compare);
                let order: Vec<_> = all.iter().map(|score| score.node as usize).collect();
                let placement = Placement::new(0);
                assert_eq!(placement.rank(&members, &key), order[..REPLICAS]);
                let demoted = placement.demoted(&members, &key);
                assert_eq!(
                    demoted,
                    order[REPLICAS..RETAINED_DEPTH.min(order.len())],
                    "slot {slot}"
                );
            }
        }
    }

    /// Cost never goes up as the sample goes up.
    #[test]
    fn exponential_is_monotonic_including_extrema_and_power_boundaries() {
        let mut samples = vec![0, 1, u64::MAX - 1, u64::MAX];
        for bit in 0..64 {
            let pivot = 1u64 << bit;
            samples.extend([pivot - 1, pivot, pivot.saturating_add(1)]);
        }
        for index in 0..20_000 {
            samples.push((u64::MAX / 20_000) * index);
        }
        samples.sort_unstable();
        for pair in samples.windows(2) {
            assert!(
                exponential_cost(pair[0]) >= exponential_cost(pair[1]),
                "{pair:?}"
            );
        }
        assert_eq!(exponential_cost(0), 64u64 << 32);
        assert_eq!(exponential_cost(u64::MAX), 1);
        assert_eq!(SLOT_COUNT, 1_048_576);
    }
}
