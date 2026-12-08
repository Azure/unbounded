//! Bounded worker-local endpoint failure tracking, independent of adaptive limits.

use super::{Deadline, Error, Result};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    marker::PhantomData,
    rc::Rc,
    time::{Duration, Instant},
};

/// Local endpoint health with bounded records and completion-owned probes.
///
/// The authority belongs to one worker even when keys themselves are shared:
///
/// ```compile_fail
/// use racer_core::flow::Circuits;
/// let circuits = Circuits::<u8>::new(1, std::time::Duration::ZERO);
/// std::thread::Builder::new().spawn(move || drop(circuits));
/// ```
///
/// ```compile_fail
/// use racer_core::flow::Circuits;
/// fn require_sync<T: Sync>() {}
/// require_sync::<Circuits<u8>>();
/// ```
pub struct Circuits<K> {
    capacity: usize,

    probe_timeout: Duration,

    states: RefCell<BTreeMap<K, Circuit>>,

    probes: RefCell<BTreeSet<K>>,

    local: PhantomData<Rc<()>>,
}

/// Failure history and eligibility for one endpoint.
struct Circuit {
    failures: u32,

    retry_at: Deadline,

    probe_until: Option<Deadline>,
}

impl Circuit {
    /// Require both retry backoff and any abandoned probe timeout to expire.
    fn available(&self, now: Instant) -> bool {
        self.retry_at.elapsed(now) && self.probe_until.is_none_or(|until| until.elapsed(now))
    }
}

/// Local exclusive half-open ownership; healthy acquisitions need no record.
pub struct Probe<'a, K: Ord> {
    health: &'a Circuits<K>,

    key: Option<K>,
}

impl<K: Ord> Probe<'_, K> {
    /// Release a probe that sent no traffic, so its timeout does not keep
    /// the endpoint ineligible.
    pub fn cancel(mut self) {
        if let Some(key) = self.key.take() {
            if let Some(state) = self.health.states.borrow_mut().get_mut(&key) {
                state.probe_until = None;
            }
            self.health.probes.borrow_mut().remove(&key);
        }
    }
}

impl<K: Ord> Drop for Probe<'_, K> {
    /// Release exclusivity without erasing the probe's timeout.
    fn drop(&mut self) {
        if let Some(key) = &self.key {
            self.health.probes.borrow_mut().remove(key);
        }
    }
}

impl<K: Ord + Clone> Circuits<K> {
    /// Bound failure records and set eligibility delay for abandoned probes.
    /// A timeout beyond the clock's range never expires.
    pub const fn new(capacity: usize, probe_timeout: Duration) -> Self {
        Self {
            capacity,
            probe_timeout,
            states: RefCell::new(BTreeMap::new()),
            probes: RefCell::new(BTreeSet::new()),
            local: PhantomData,
        }
    }

    /// Acquire an exclusive half-open guard, or an untracked healthy guard.
    /// Probe capacity is checked first, so a refusal never starts the
    /// probe timeout.
    pub fn acquire(&self, key: &K, now: Instant) -> Result<Probe<'_, K>> {
        let probe = self.states.borrow().contains_key(key);
        if probe
            && !self.probes.borrow().contains(key)
            && self.probes.borrow().len() >= self.capacity
        {
            return Err(Error::Overloaded);
        }
        if !self.try_acquire(key, now) {
            return Err(Error::Unavailable);
        }
        let key = if probe {
            // Complete application cloning before publishing exclusive ownership.
            let indexed = key.clone();
            let owned = key.clone();
            self.probes.borrow_mut().insert(indexed);
            Some(owned)
        } else {
            None
        };
        Ok(Probe { health: self, key })
    }

    /// Remove failure state without releasing any owned probe.
    pub fn success(&self, key: &K) {
        self.states.borrow_mut().remove(key);
    }

    /// Record a caller-classified failure using caller-selected retry jitter.
    /// A retry beyond the clock's range never expires on its own.
    pub fn failure(
        &self,
        key: &K,
        now: Instant,
        backoff: impl FnOnce(&K, u32) -> Duration,
    ) -> Result<()> {
        let mut states = self.states.borrow_mut();
        if !states.contains_key(key) && states.len() >= self.capacity {
            return Err(Error::Overloaded);
        }
        let state = states.entry(key.clone()).or_insert(Circuit {
            failures: 0,
            retry_at: Deadline::At(now),
            probe_until: None,
        });
        state.failures = state.failures.saturating_add(1);
        state.retry_at = Deadline::after(now, backoff(key, state.failures));
        state.probe_until = None;
        Ok(())
    }

    /// Routing hint only; actual work must acquire an exclusive probe.
    pub fn available(&self, key: &K, now: Instant) -> bool {
        !self.probes.borrow().contains(key)
            && self
                .states
                .borrow()
                .get(key)
                .is_none_or(|s| s.available(now))
    }

    /// Admit an unowned probe that becomes eligible again after its timeout.
    pub fn try_acquire(&self, key: &K, now: Instant) -> bool {
        if self.probes.borrow().contains(key) {
            return false;
        }
        let mut states = self.states.borrow_mut();
        let Some(state) = states.get_mut(key) else {
            return true;
        };
        if !state.available(now) {
            return false;
        }
        state.probe_until = Some(Deadline::after(now, self.probe_timeout));
        true
    }

    /// Forget excluded failure records without releasing owned probes.
    pub fn retain(&self, keys: &[K]) {
        self.states.borrow_mut().retain(|key, _| keys.contains(key));
    }

    /// Count retained failure records, not active probes.
    pub fn len(&self) -> usize {
        self.states.borrow().len()
    }

    /// Whether no failure records remain, independently of owned probes.
    pub fn is_empty(&self) -> bool {
        self.states.borrow().is_empty()
    }
}

/// Endpoint state transition and ownership contracts.
#[cfg(test)]
#[allow(clippy::disallowed_methods)] // Tests build instants to feed the API.
mod tests {
    use super::*;

    /// Oversized retry delays stay closed to probes until explicit success.
    #[test]
    fn duration_overflow_endpoint_backoff() {
        let now = Instant::now();
        assert!(now.checked_add(Duration::MAX).is_none());
        for delay in [
            Duration::ZERO,
            Duration::from_secs(1),
            Duration::from_secs(u64::from(u32::MAX)),
            Duration::MAX,
        ] {
            let health = Circuits::new(1, Duration::ZERO);
            health.failure(&7, now, |_, _| delay).unwrap();
            assert_eq!(health.available(&7, now), delay.is_zero());
            if let Some(due) = now.checked_add(delay) {
                assert!(health.acquire(&7, due).is_ok());
            } else {
                let later = now + Duration::from_secs(60);
                assert!(!health.available(&7, later));
                assert!(matches!(health.acquire(&7, later), Err(Error::Unavailable)));
                assert_eq!(
                    health.failure(&8, later, |_, _| Duration::ZERO),
                    Err(Error::Overloaded)
                );
            }
            health.success(&7);
            assert!(health.acquire(&7, now).is_ok());
        }
    }

    /// Oversized abandoned-probe timeouts never expire or lose ownership.
    #[test]
    fn duration_overflow_endpoint_probe_timeout() {
        let now = Instant::now();
        for delay in [
            Duration::ZERO,
            Duration::from_secs(1),
            Duration::from_secs(u64::from(u32::MAX)),
            Duration::MAX,
        ] {
            let health = Circuits::new(1, delay);
            health.failure(&7, now, |_, _| Duration::ZERO).unwrap();
            let probe = health.acquire(&7, now).unwrap();
            assert!(!health.available(&7, now));
            drop(probe);
            assert_eq!(health.available(&7, now), delay.is_zero());
            if let Some(due) = now.checked_add(delay) {
                assert!(health.try_acquire(&7, due));
            } else {
                assert!(!health.try_acquire(&7, now + Duration::from_secs(60)));
            }
            health.success(&7);
            assert!(health.acquire(&7, now).is_ok());
        }
    }

    /// Failed key cloning must not leave an exclusive probe without an owner.
    #[test]
    fn probe_clone_panic_allows_acquisition_after_timeout() {
        use std::{
            panic::{AssertUnwindSafe, catch_unwind},
            sync::atomic::{AtomicUsize, Ordering},
        };

        static CLONES: AtomicUsize = AtomicUsize::new(0);
        static PANIC_AT: AtomicUsize = AtomicUsize::new(usize::MAX);

        /// A single endpoint with controllable clone failure.
        #[derive(Eq, Ord, PartialEq, PartialOrd)]
        struct Key;

        impl Clone for Key {
            /// Fail at the selected clone during probe acquisition.
            fn clone(&self) -> Self {
                let clone = CLONES.fetch_add(1, Ordering::SeqCst) + 1;
                assert_ne!(clone, PANIC_AT.load(Ordering::SeqCst), "key clone failed");
                Self
            }
        }

        for panic_at in [1, 2] {
            let now = Instant::now();
            let timeout = Duration::from_secs(1);
            let health = Circuits::new(1, timeout);
            health.failure(&Key, now, |_, _| Duration::ZERO).unwrap();
            CLONES.store(0, Ordering::SeqCst);
            PANIC_AT.store(panic_at, Ordering::SeqCst);
            let result = catch_unwind(AssertUnwindSafe(|| health.acquire(&Key, now)));
            PANIC_AT.store(usize::MAX, Ordering::SeqCst);
            assert!(result.is_err());
            assert_eq!(CLONES.load(Ordering::SeqCst), panic_at);
            assert!(!health.available(&Key, now));
            let retry = now + timeout;
            let probe = health
                .acquire(&Key, retry)
                .expect("probe must not be stranded");
            assert!(!health.available(&Key, retry + timeout));
            drop(probe);
            assert!(health.acquire(&Key, retry + timeout).is_ok());
        }
    }

    /// Keep an owned probe exclusive through success and retention changes.
    #[test]
    fn bounded_backoff_and_owned_probe_survive_retention_and_success() {
        let now = Instant::now();
        let health = Circuits::new(1, Duration::from_secs(1));
        assert!(health.try_acquire(&7, now));
        health
            .failure(&7, now, |key, failures| {
                assert_eq!((*key, failures), (7, 1));
                Duration::from_secs(2)
            })
            .unwrap();
        assert_eq!(
            health.failure(&8, now, |_, _| Duration::ZERO),
            Err(Error::Overloaded)
        );
        assert!(!health.available(&7, now));
        let retry = now + Duration::from_secs(2);
        let probe = health.acquire(&7, retry).unwrap();
        assert!(!health.try_acquire(&7, retry + Duration::from_secs(5)));
        health.success(&7);
        health.retain(&[]);
        assert!(!health.available(&7, retry));
        drop(probe);
        assert!(health.available(&7, retry));
        assert!(health.is_empty());
    }

    /// Abandonment preserves timeout and failure history never overflows.
    #[test]
    fn dropped_probe_preserves_timeout_and_failures_saturate() {
        let now = Instant::now();
        let health = Circuits::new(1, Duration::from_secs(1));
        health.failure(&(), now, |_, _| Duration::ZERO).unwrap();
        drop(health.acquire(&(), now).unwrap());
        assert!(!health.try_acquire(&(), now));
        assert!(health.try_acquire(&(), now + Duration::from_secs(1)));
        health.states.borrow_mut().get_mut(&()).unwrap().failures = u32::MAX;
        health
            .failure(&(), now, |_, n| {
                assert_eq!(n, u32::MAX);
                Duration::ZERO
            })
            .unwrap();
        health.retain(&[]);
        assert_eq!(health.len(), 0);
        assert_eq!(
            Circuits::new(0, Duration::ZERO).failure(&(), now, |_, _| Duration::ZERO),
            Err(Error::Overloaded)
        );
    }

    /// Probe capacity and failure records remain independent after success,
    /// and a capacity refusal does not start the refused key's timeout.
    #[test]
    fn full_probe_set_rejection_keeps_endpoint_eligible() {
        let now = Instant::now();
        let timeout = Duration::from_secs(1);
        let health = Circuits::new(1, timeout);
        health.failure(&7, now, |_, _| Duration::ZERO).unwrap();
        let held = health.acquire(&7, now).unwrap();
        health.success(&7);
        assert!(health.is_empty());
        assert!(
            health.acquire(&9, now).is_ok(),
            "healthy work needs no slot"
        );

        health.failure(&8, now, |_, _| Duration::ZERO).unwrap();
        assert!(health.available(&8, now));
        assert!(matches!(health.acquire(&8, now), Err(Error::Overloaded)));
        drop(held);
        assert!(health.available(&8, now));
        let probe = health.acquire(&8, now).unwrap();
        assert!(matches!(health.acquire(&8, now), Err(Error::Unavailable)));
        drop(probe);
        assert!(matches!(health.acquire(&8, now), Err(Error::Unavailable)));
        assert!(health.acquire(&8, now + timeout).is_ok());
    }

    /// A canceled probe releases exclusivity and its timeout; healthy guards
    /// and later failures are unaffected.
    #[test]
    fn canceled_probe_keeps_endpoint_eligible() {
        let now = Instant::now();
        let health = Circuits::new(1, Duration::from_secs(1));
        health.acquire(&9, now).unwrap().cancel();
        assert!(health.is_empty());
        health.failure(&7, now, |_, _| Duration::ZERO).unwrap();
        health.acquire(&7, now).unwrap().cancel();
        assert!(health.available(&7, now));
        assert_eq!(health.len(), 1);
        let probe = health.acquire(&7, now).unwrap();
        assert!(!health.available(&7, now));
        health
            .failure(&7, now, |_, _| Duration::from_secs(5))
            .unwrap();
        probe.cancel();
        assert!(!health.available(&7, now));
        assert!(health.available(&7, now + Duration::from_secs(5)));
    }
}
