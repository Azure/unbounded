//! Exponential retry backoff shared by every retry loop in the dataplane.
//!
//! The delay before retry `n` (1 for the first retry) is `base * 2^(n-1)`, capped at `cap`.
//! [`Backoff::jittered`] picks a delay in the upper half of that, so callers that fail together
//! do not retry together, and a retry never waits less than half the plain delay.

use crate::rng::SplitMix64;
use std::time::Duration;

/// One exponential backoff curve.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Backoff {
    /// Delay before the first retry.
    pub base: Duration,
    /// Largest delay.
    pub cap: Duration,
}

impl Backoff {
    /// Failures of a remote party: a peer link or a prefetch owner. 100 ms doubling to 10 s, so a
    /// dead peer costs at most one attempt per 5 to 10 s per worker, and a peer that failed once
    /// is retried within 100 ms.
    pub const REMOTE: Self = Self::new(Duration::from_millis(100), Duration::from_secs(10));

    pub const fn new(base: Duration, cap: Duration) -> Self {
        Self { base, cap }
    }

    /// Delay before retry `attempt`; zero for attempt 0 (the first try).
    pub fn delay(self, attempt: u32) -> Duration {
        match attempt {
            0 => Duration::ZERO,
            attempt => self
                .base
                .saturating_mul(1 << (attempt - 1).min(31))
                .min(self.cap),
        }
    }

    /// [`Self::delay`] reduced by up to half, chosen deterministically from `seed` and `attempt`.
    /// Equal seeds give equal delays; any seed is valid.
    pub fn jittered(self, attempt: u32, seed: u64) -> Duration {
        let full = self.delay(attempt);
        let half = full / 2;
        let span = u64::try_from(half.as_nanos())
            .unwrap_or(u64::MAX)
            .saturating_add(1);
        let mix = SplitMix64::new(seed ^ (u64::from(attempt) << 32)).next_u64();
        full - half + Duration::from_nanos(mix % span)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn delay_doubles_from_base_to_cap() {
        let curve = Backoff::new(2 * MS, 250 * MS);
        assert_eq!(curve.delay(0), Duration::ZERO);
        assert_eq!(curve.delay(1), 2 * MS);
        assert_eq!(curve.delay(2), 4 * MS);
        assert_eq!(curve.delay(7), 128 * MS);
        assert_eq!(curve.delay(8), 250 * MS);
        assert_eq!(curve.delay(u32::MAX), 250 * MS);
        for attempt in 0..64 {
            assert!(curve.delay(attempt) <= curve.delay(attempt + 1));
        }
    }

    #[test]
    fn remote_curve_parameters() {
        assert_eq!(Backoff::REMOTE.delay(1), 100 * MS);
        assert_eq!(Backoff::REMOTE.delay(2), 200 * MS);
        assert_eq!(Backoff::REMOTE.delay(7), 6400 * MS);
        assert_eq!(Backoff::REMOTE.delay(8), Duration::from_secs(10));
    }

    #[test]
    fn jitter_stays_in_the_upper_half_and_spreads() {
        let curve = Backoff::REMOTE;
        for attempt in 1..40 {
            let full = curve.delay(attempt);
            for seed in [0, 1, 7, u64::MAX] {
                let delay = curve.jittered(attempt, seed);
                assert!(
                    delay >= full / 2 && delay <= full,
                    "{attempt} {seed}: {delay:?}"
                );
                assert_eq!(delay, curve.jittered(attempt, seed));
            }
        }
        let spread: std::collections::BTreeSet<_> =
            (0..64).map(|seed| curve.jittered(3, seed)).collect();
        assert!(spread.len() > 32);
    }

    #[test]
    fn edge_curves_do_not_overflow() {
        assert_eq!(Backoff::REMOTE.jittered(0, 5), Duration::ZERO);
        let zero = Backoff::new(Duration::ZERO, Duration::ZERO);
        assert_eq!(zero.jittered(9, 1), Duration::ZERO);
        let huge = Backoff::new(Duration::MAX, Duration::MAX);
        assert_eq!(huge.delay(40), Duration::MAX);
        assert!(huge.jittered(40, 3) >= Duration::MAX / 2);
    }
}
