//! Shared adaptive admission for peer recovery.
//!
//! Adaptive permits retain shared capacity until their last owner leaves.
use crate::{Error, Result};
use racer_core::flow::{AdaptiveOutcome as Outcome, Deadline};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// Limits and time intervals for shared adaptive admission.
#[derive(Clone, Copy)]
pub struct Config {
    /// Fixed cap on aggregate active operations.
    pub total: usize,

    /// Maximum active operations for one key before failure reductions.
    pub per_key: usize,

    /// Maximum retained peer records, including idle backoff history.
    pub capacity: usize,

    /// Peer retry delay after an immediate-link failure or failed probe.
    /// A retry beyond the clock's range keeps the peer circuit open indefinitely.
    pub backoff: Duration,

    /// Longest interval between one-slot verified-success recoveries of a
    /// reduced per-key limit. A limit also recovers one slot per `limit`
    /// verified completions since its last change, about one per round trip,
    /// so recovery scales with throughput.
    pub recovery: Duration,

    /// Minimum idle age before an eligible peer record can be replaced.
    pub retire_after: Duration,
}

/// Admission observations emitted synchronously in state-transition order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// Aggregate, per-key, or record capacity rejected the attempt.
    Rejected,

    /// Peer backoff or an owned probe rejected the attempt.
    CircuitRejected,

    /// An operation now owns active admission.
    Accepted,

    /// An accepted operation owns the exclusive recovery probe.
    Probe,

    /// Caller-reported verified success was observed.
    Verified,

    /// Caller-reported immediate-link failure was observed.
    LinkFailure,
}

/// Callbacks run synchronously under the admission lock and must not reenter it.
pub trait Observer {
    /// Record an admission or outcome event without reentering the owner.
    fn event(&self, event: Event);

    /// Record on the caller's shard. Unsharded observers keep the default behavior.
    fn event_on(&self, _shard: usize, event: Event) {
        self.event(event);
    }

    /// Publish the current active count without reentering the owner.
    fn active(&self, active: usize);
}

/// Fixed total and adaptive per-key admission with generation-fenced peer recovery.
pub struct Adaptive<K, O> {
    config: Config,

    state: Mutex<State<K>>,

    observer: O,

    now: Box<dyn Fn() -> Instant + Send + Sync>,
}

/// Mutex-protected aggregate admission and bounded peer records.
struct State<K> {
    active: usize,

    peers: BTreeMap<K, Peer>,
}

/// Per-key recovery state retained while any permit remains active.
struct Peer {
    active: usize,

    limit: usize,

    /// Exhaustion blocks peer evidence and admission until all permits drain.
    generation: Option<u64>,

    retry: Option<Deadline>,

    probe: bool,

    /// Verified completions since the limit last changed.
    credit: usize,

    updated: Instant,

    /// Start of the current idle interval, independent of recovery throttling.
    idle_since: Option<Instant>,
}

/// An admitted operation; the final shared owner releases capacity.
pub struct Permit<K: Ord + Clone, O: Observer> {
    owner: Arc<Adaptive<K, O>>,

    key: K,

    generation: u64,

    probe: bool,
    shard: usize,
}

impl<K: Ord + Clone, O: Observer> Adaptive<K, O> {
    /// Validate positive limits.
    pub fn new(
        config: Config,
        observer: O,
        now: impl Fn() -> Instant + Send + Sync + 'static,
    ) -> Result<Arc<Self>> {
        if config.total == 0
            || config.per_key == 0
            || config.per_key > config.total
            || config.capacity == 0
        {
            return Err(Error::InvalidInput);
        }
        Ok(Arc::new(Self {
            config,
            observer,
            now: Box::new(now),
            state: Mutex::new(State {
                active: 0,
                peers: BTreeMap::new(),
            }),
        }))
    }

    /// Hint whether peer backoff permits an attempt; this does not reserve capacity.
    pub fn available(&self, key: &K) -> bool {
        let now = (self.now)();
        self.state.lock().is_ok_and(|s| {
            s.peers.get(key).is_none_or(|p| {
                p.generation.is_some() && !p.probe && p.retry.is_none_or(|at| at.elapsed(now))
            })
        })
    }

    /// Admit work or one exclusive recovery probe without waiting.
    pub fn acquire(self: &Arc<Self>, key: &K) -> Result<Arc<Permit<K, O>>> {
        self.acquire_on(key, 0)
    }

    /// Retain the caller's observer shard through completion.
    pub fn acquire_on(self: &Arc<Self>, key: &K, shard: usize) -> Result<Arc<Permit<K, O>>> {
        let now = (self.now)();
        // Drop retired keys after the guard on every exit, since Drop may reenter.
        let retired;
        let mut state = self.state.lock().map_err(|_| Error::Unavailable)?;
        if state.active >= self.config.total {
            self.observer.event_on(shard, Event::Rejected);
            return Err(Error::Overloaded);
        }
        if !state.peers.contains_key(key) && state.peers.len() == self.config.capacity {
            retired = state
                .peers
                .extract_if(.., |_, p| {
                    p.active == 0
                        && !p.probe
                        && p.retry.is_none_or(|retry| retry.elapsed(now))
                        && p.idle_since.is_some_and(|since| {
                            now.saturating_duration_since(since) >= self.config.retire_after
                        })
                })
                .next();
            if retired.is_none() {
                self.observer.event_on(shard, Event::Rejected);
                return Err(Error::Overloaded);
            }
        }
        let peer = state.peers.entry(key.clone()).or_insert(Peer {
            active: 0,
            limit: self.config.per_key,
            generation: Some(0),
            retry: None,
            probe: false,
            credit: 0,
            updated: now,
            idle_since: None,
        });
        if peer.generation.is_none() || peer.probe || peer.retry.is_some_and(|at| !at.elapsed(now))
        {
            self.observer.event_on(shard, Event::CircuitRejected);
            return Err(Error::Unavailable);
        }
        if peer.active >= peer.limit {
            self.observer.event_on(shard, Event::Rejected);
            return Err(Error::Overloaded);
        }
        let probe = peer.retry.is_some();
        peer.probe = probe;
        peer.active += 1;
        peer.idle_since = None;
        let generation = peer
            .generation
            .expect("admission rejects exhausted generations");
        state.active += 1;
        self.observer.active(state.active);
        self.observer.event_on(shard, Event::Accepted);
        if probe {
            self.observer.event_on(shard, Event::Probe);
        }
        Ok(Arc::new(Permit {
            owner: self.clone(),
            key: key.clone(),
            generation,
            probe,
            shard,
        }))
    }
}

impl<K: Ord + Clone, O: Observer> Permit<K, O> {
    /// Apply caller evidence while retaining admission through completion.
    pub fn observe(&self, outcome: Outcome) {
        let now = (self.owner.now)();
        let Ok(mut state) = self.owner.state.lock() else {
            return;
        };
        let config = self.owner.config;
        let peer = state
            .peers
            .get_mut(&self.key)
            .expect("live permit retains key");
        let event = match outcome {
            Outcome::Verified => Event::Verified,
            Outcome::PeerFailure => Event::LinkFailure,
            Outcome::Neutral => return,
        };
        self.owner.observer.event_on(self.shard, event);
        if peer.generation != Some(self.generation) {
            return;
        }
        match outcome {
            Outcome::PeerFailure => {
                peer.limit = (peer.limit / 2).max(1);
                peer.credit = 0;
                peer.generation = self.generation.checked_add(1);
                peer.retry = Some(Deadline::after(now, config.backoff));
                peer.updated = now;
            }
            Outcome::Verified => {
                if peer.retry.is_some() && !self.probe {
                    return;
                }
                peer.retry = None;
                if peer.limit >= config.per_key {
                    return;
                }
                peer.credit = peer.credit.saturating_add(1);
                if recovers(peer.credit, peer.limit, peer.updated, now, config.recovery) {
                    peer.limit = peer.limit.saturating_add(1).min(config.per_key);
                    peer.credit = 0;
                    peer.updated = now;
                }
            }
            Outcome::Neutral => {}
        }
    }
}

/// Additive increase: one slot per `limit` verified completions (about one per
/// round trip, as in TCP congestion avoidance) or after `recovery` elapses.
fn recovers(
    credit: usize,
    limit: usize,
    updated: Instant,
    now: Instant,
    recovery: Duration,
) -> bool {
    credit >= limit || now.saturating_duration_since(updated) >= recovery
}

impl<K: Ord + Clone, O: Observer> Drop for Permit<K, O> {
    /// Release final ownership and renew backoff for an unsuccessful probe.
    fn drop(&mut self) {
        let Ok(mut state) = self.owner.state.lock() else {
            return;
        };
        let now = (self.owner.now)();
        let peer = state
            .peers
            .get_mut(&self.key)
            .expect("live permit retains key");
        peer.active -= 1;
        if peer.active == 0 {
            // No live permit can carry a reused generation after this point.
            peer.generation.get_or_insert(0);
            peer.idle_since = Some(now);
        }
        if self.probe {
            peer.probe = false;
            if peer.retry.is_some() {
                peer.retry = Some(Deadline::after(now, self.owner.config.backoff));
                peer.updated = now;
            }
        }
        state.active -= 1;
        self.owner.observer.active(state.active);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::OnceLock;

    /// Synchronous observer recording emitted events and gauges.
    #[derive(Default)]
    struct Counts {
        events: Mutex<Vec<Event>>,

        active: Mutex<usize>,
    }

    impl Observer for Counts {
        /// Append an event in emission order.
        fn event(&self, event: Event) {
            self.events.lock().unwrap().push(event);
        }

        /// Save the latest active-work gauge.
        fn active(&self, active: usize) {
            *self.active.lock().unwrap() = active;
        }
    }

    /// Return small limits with independent backoff and recovery intervals.
    fn config() -> Config {
        Config {
            total: 4,
            per_key: 4,
            capacity: 2,
            backoff: Duration::from_millis(250),
            recovery: Duration::from_secs(1),
            retire_after: Duration::from_secs(60),
        }
    }

    /// Oversized peer backoff must not panic, poison state, or retire early.
    #[test]
    fn duration_overflow_adaptive_failure() {
        let owner = Adaptive::new(
            Config {
                capacity: 1,
                backoff: Duration::MAX,
                retire_after: Duration::ZERO,
                ..config()
            },
            Counts::default(),
            Instant::now,
        )
        .unwrap();
        let stale = owner.acquire(&1).unwrap();
        let failed = owner.acquire(&1).unwrap();
        failed.observe(Outcome::PeerFailure);
        stale.observe(Outcome::Verified);
        assert!(!owner.available(&1));
        drop((stale, failed));
        assert_eq!(owner.state.lock().unwrap().active, 0);
        assert_eq!(*owner.observer.active.lock().unwrap(), 0);
        assert!(matches!(owner.acquire(&1), Err(Error::Unavailable)));
        assert!(matches!(owner.acquire(&2), Err(Error::Overloaded)));
    }

    /// Renewing a probe can overflow even when its previous retry was finite.
    #[test]
    fn duration_overflow_adaptive_probe_drop() {
        let owner = Adaptive::new(
            Config {
                backoff: Duration::MAX,
                ..config()
            },
            Counts::default(),
            Instant::now,
        )
        .unwrap();
        drop(owner.acquire(&1).unwrap());
        owner.state.lock().unwrap().peers.get_mut(&1).unwrap().retry =
            Some(Deadline::At(Instant::now()));
        let probe = owner.acquire(&1).unwrap();
        drop(probe);
        assert_eq!(owner.state.lock().unwrap().active, 0);
        assert_eq!(*owner.observer.active.lock().unwrap(), 0);
        assert!(!owner.available(&1));
        assert!(matches!(owner.acquire(&1), Err(Error::Unavailable)));
        assert!(owner.acquire(&2).is_ok());
    }

    /// Elapsed-time limits accept huge durations without forming deadlines.
    #[test]
    fn duration_overflow_elapsed_limits_remain_valid() {
        let owner = Adaptive::new(
            Config {
                capacity: 1,
                backoff: Duration::ZERO,
                recovery: Duration::MAX,
                retire_after: Duration::MAX,
                ..config()
            },
            Counts::default(),
            Instant::now,
        )
        .unwrap();
        let work = owner.acquire(&1).unwrap();
        work.observe(Outcome::PeerFailure);
        drop(work);
        let probe = owner.acquire(&1).unwrap();
        probe.observe(Outcome::Verified);
        drop(probe);
        assert!(owner.available(&1));
        assert_eq!(
            owner.state.lock().unwrap().peers[&1].limit,
            config().per_key / 2
        );
        assert!(matches!(owner.acquire(&2), Err(Error::Overloaded)));
        assert!(owner.acquire(&1).is_ok());
    }

    /// Retired keys can reenter after publication; rejected attempts keep accounting.
    #[test]
    fn adaptive_retired_key_drop_can_reenter_after_unlock() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        static OWNER: OnceLock<std::sync::Weak<Adaptive<Key, Counts>>> = OnceLock::new();
        static WATCH: AtomicBool = AtomicBool::new(false);
        static DROPS: AtomicUsize = AtomicUsize::new(0);
        static BLOCKED: AtomicUsize = AtomicUsize::new(0);

        #[derive(Clone, Eq, Ord, PartialEq, PartialOrd)]
        struct Key(u8);

        impl Drop for Key {
            fn drop(&mut self) {
                if self.0 != 1 || !WATCH.load(Ordering::SeqCst) {
                    return;
                }
                let Some(owner) = OWNER.get().and_then(std::sync::Weak::upgrade) else {
                    return;
                };
                DROPS.fetch_add(1, Ordering::SeqCst);
                let Ok(state) = owner.state.try_lock() else {
                    BLOCKED.fetch_add(1, Ordering::SeqCst);
                    return;
                };
                assert_eq!(state.active, 2);
                assert_eq!(state.peers.len(), 2);
                assert!(state.peers.keys().all(|key| key.0 != 1));
                assert_eq!(state.peers[&Key(3)].active, 1);
                drop(state);
                assert!(owner.available(&Key(3)));
            }
        }

        let owner = Adaptive::new(
            Config {
                total: 2,
                per_key: 1,
                backoff: Duration::MAX,
                ..config()
            },
            Counts::default(),
            Instant::now,
        )
        .unwrap();
        assert!(OWNER.set(Arc::downgrade(&owner)).is_ok());
        let one = owner.acquire(&Key(1)).unwrap();
        let two = owner.acquire(&Key(2)).unwrap();
        assert!(matches!(owner.acquire(&Key(3)), Err(Error::Overloaded)));
        assert_eq!(owner.state.lock().unwrap().active, 2);
        drop(one);
        WATCH.store(true, Ordering::SeqCst);

        assert!(matches!(owner.acquire(&Key(2)), Err(Error::Overloaded)));
        two.observe(Outcome::PeerFailure);
        assert!(matches!(owner.acquire(&Key(2)), Err(Error::Unavailable)));
        assert!(matches!(owner.acquire(&Key(3)), Err(Error::Overloaded)));
        assert_eq!(DROPS.load(Ordering::SeqCst), 0);
        {
            let mut state = owner.state.lock().unwrap();
            assert_eq!(state.active, 1);
            assert_eq!(state.peers.len(), 2);
            let idle = state.peers.values_mut().next().unwrap();
            assert_eq!(idle.active, 0);
            idle.idle_since = Some(Instant::now() - config().retire_after);
        }
        assert_eq!(*owner.observer.active.lock().unwrap(), 1);

        let replacement = owner.acquire(&Key(3)).unwrap();
        WATCH.store(false, Ordering::SeqCst);
        assert_eq!(DROPS.load(Ordering::SeqCst), 1);
        assert_eq!(BLOCKED.load(Ordering::SeqCst), 0);
        assert_eq!(*owner.observer.active.lock().unwrap(), 2);
        assert_eq!(
            *owner.observer.events.lock().unwrap(),
            [
                Event::Accepted,
                Event::Accepted,
                Event::Rejected,
                Event::Rejected,
                Event::LinkFailure,
                Event::CircuitRejected,
                Event::Rejected,
                Event::Accepted,
            ]
        );
        drop((two, replacement));
        assert_eq!(owner.state.lock().unwrap().active, 0);
        assert_eq!(*owner.observer.active.lock().unwrap(), 0);
        assert!(owner.acquire(&Key(3)).is_ok());
    }

    /// A caller-owned clock drives backoff without reading wall time.
    #[test]
    fn explicit_clock_drives_peer_backoff() {
        thread_local! {
            static BASE: Instant = Instant::now();
            static OFFSET: std::cell::Cell<Duration> = const { std::cell::Cell::new(Duration::ZERO) };
        }
        fn clock() -> Instant {
            BASE.with(|base| *base + OFFSET.get())
        }
        let owner = Adaptive::new(config(), Counts::default(), clock).unwrap();
        let failed = owner.acquire(&1).unwrap();
        failed.observe(Outcome::PeerFailure);
        drop(failed);
        assert!(!owner.available(&1));
        OFFSET.set(config().backoff - Duration::from_millis(1));
        assert!(!owner.available(&1));
        OFFSET.set(config().backoff);
        assert!(owner.available(&1));
        let probe = owner.acquire(&1).unwrap();
        probe.observe(Outcome::PeerFailure);
        drop(probe);
        assert!(!owner.available(&1));
    }

    /// Stale success cannot undo failure and shared fences retain active work.
    #[test]
    fn fences_generation_exclusivity() {
        let owner = Adaptive::new(config(), Counts::default(), Instant::now).unwrap();
        let old = owner.acquire(&1).unwrap();
        let failed = owner.acquire(&1).unwrap();
        failed.observe(Outcome::PeerFailure);
        old.observe(Outcome::Verified);
        assert!(!owner.available(&1));
        let fence = failed.clone();
        drop((old, failed));
        assert_eq!(*owner.observer.active.lock().unwrap(), 1);
        drop(fence);
        owner.state.lock().unwrap().peers.get_mut(&1).unwrap().retry =
            Some(Deadline::At(Instant::now()));
        let probe = owner.acquire(&1).unwrap();
        assert!(matches!(owner.acquire(&1), Err(Error::Unavailable)));
        probe.observe(Outcome::Verified);
        assert!(!owner.available(&1));
        drop(probe);
        assert!(owner.available(&1));
    }

    /// Failed probes cannot clear retry, even at the last generation.
    #[test]
    fn generation_exhaustion_fences_failed_probe_success() {
        for generation in [0, u64::MAX - 1, u64::MAX] {
            let owner = Adaptive::new(config(), Counts::default(), Instant::now).unwrap();
            drop(owner.acquire(&1).unwrap());
            {
                let mut state = owner.state.lock().unwrap();
                let peer = state.peers.get_mut(&1).unwrap();
                peer.generation = Some(generation);
                peer.retry = Some(Deadline::At(Instant::now()));
            }
            let probe = owner.acquire(&1).unwrap();
            let fence = probe.clone();
            probe.observe(Outcome::PeerFailure);
            probe.observe(Outcome::Verified);
            assert!(owner.state.lock().unwrap().peers[&1].retry.is_some());
            assert!(!owner.available(&1));
            drop(probe);
            assert_eq!(*owner.observer.active.lock().unwrap(), 1);
            assert!(matches!(owner.acquire(&1), Err(Error::Unavailable)));
            drop(fence);
            assert_eq!(*owner.observer.active.lock().unwrap(), 0);
            assert!(matches!(owner.acquire(&1), Err(Error::Unavailable)));
            owner.state.lock().unwrap().peers.get_mut(&1).unwrap().retry =
                Some(Deadline::At(Instant::now()));
            let recovered = owner.acquire(&1).unwrap();
            recovered.observe(Outcome::Verified);
            assert!(!owner.available(&1));
            drop(recovered);
            assert!(owner.available(&1));
        }
    }

    /// Exhaustion fences every old permit and resets only after final release.
    #[test]
    fn generation_exhaustion_waits_for_live_permits_before_reuse() {
        let owner = Adaptive::new(
            Config {
                backoff: Duration::ZERO,
                recovery: Duration::ZERO,
                ..config()
            },
            Counts::default(),
            Instant::now,
        )
        .unwrap();
        let old = owner.acquire(&1).unwrap();
        owner
            .state
            .lock()
            .unwrap()
            .peers
            .get_mut(&1)
            .unwrap()
            .generation = Some(u64::MAX);
        let failed = owner.acquire(&1).unwrap();
        let fence = failed.clone();
        failed.observe(Outcome::PeerFailure);
        failed.observe(Outcome::PeerFailure);
        assert_eq!(owner.state.lock().unwrap().peers[&1].limit, 2);
        assert!(!owner.available(&1));
        drop(failed);
        drop(fence);
        assert_eq!(*owner.observer.active.lock().unwrap(), 1);
        assert!(matches!(owner.acquire(&1), Err(Error::Unavailable)));
        assert!(owner.acquire(&2).is_ok());
        drop(old);
        assert_eq!(*owner.observer.active.lock().unwrap(), 0);
        assert!(owner.available(&1));
        let recovered = owner.acquire(&1).unwrap();
        recovered.observe(Outcome::Verified);
        drop(recovered);
        assert!(owner.available(&1));
        assert_eq!(owner.state.lock().unwrap().peers[&1].limit, 3);
    }

    /// With a frozen clock, a reduced per-key limit recovers one slot per
    /// `limit` verified completions and stops at its ceiling.
    #[test]
    fn verified_completions_recover_one_peer_slot_per_limit() {
        fn now() -> Instant {
            static NOW: OnceLock<Instant> = OnceLock::new();
            *NOW.get_or_init(Instant::now)
        }

        let config = Config {
            total: 64,
            per_key: 32,
            ..config()
        };
        let owner = Adaptive::new(config, Counts::default(), now).unwrap();
        let work = owner.acquire(&1).unwrap();
        {
            let mut state = owner.state.lock().unwrap();
            let peer = state.peers.get_mut(&1).unwrap();
            peer.limit = 2;
            peer.updated = now();
        }
        work.observe(Outcome::Verified);
        assert_eq!(owner.state.lock().unwrap().peers[&1].limit, 2);
        work.observe(Outcome::Verified);
        assert_eq!(owner.state.lock().unwrap().peers[&1].limit, 3);
        // Credit restarts at each change: three more completions add one slot.
        for _ in 0..2 {
            work.observe(Outcome::Verified);
        }
        assert_eq!(owner.state.lock().unwrap().peers[&1].limit, 3);
        work.observe(Outcome::Verified);
        assert_eq!(owner.state.lock().unwrap().peers[&1].limit, 4);
        for _ in 0..10_000 {
            work.observe(Outcome::Verified);
        }
        assert_eq!(owner.state.lock().unwrap().peers[&1].limit, config.per_key);
    }

    /// Idle age and recovery use independent clocks without wall-clock sleeps.
    mod idle_retirement {
        use super::*;
        use std::cell::Cell;

        thread_local! {
            static CLOCK: Cell<Instant> = Cell::new(Instant::now());
        }

        fn now() -> Instant {
            CLOCK.get()
        }

        fn advance(duration: Duration) {
            CLOCK.set(now() + duration);
        }

        #[test]
        fn waits_from_last_owner_and_restarts_after_reuse() {
            for outcome in [Outcome::Neutral, Outcome::Verified] {
                let config = Config {
                    capacity: 1,
                    recovery: Duration::MAX,
                    ..config()
                };
                let owner = Adaptive::new(config, Counts::default(), now).unwrap();
                let first = owner.acquire(&1).unwrap();
                let last = owner.acquire(&1).unwrap();
                let fence = last.clone();
                advance(config.retire_after);
                first.observe(outcome);
                drop(first);
                advance(config.retire_after);
                drop(last);
                assert_eq!(owner.state.lock().unwrap().peers[&1].active, 1);
                assert!(matches!(owner.acquire(&2), Err(Error::Overloaded)));
                drop(fence);
                assert!(matches!(owner.acquire(&2), Err(Error::Overloaded)));

                advance(config.retire_after - Duration::from_nanos(1));
                assert!(matches!(owner.acquire(&2), Err(Error::Overloaded)));
                let reused = owner.acquire(&1).unwrap();
                advance(config.retire_after);
                assert!(matches!(owner.acquire(&2), Err(Error::Overloaded)));
                drop(reused);
                assert!(matches!(owner.acquire(&2), Err(Error::Overloaded)));
                advance(config.retire_after - Duration::from_nanos(1));
                assert!(matches!(owner.acquire(&2), Err(Error::Overloaded)));
                advance(Duration::from_nanos(1));
                let replacement = owner.acquire(&2).unwrap();
                assert!(!owner.state.lock().unwrap().peers.contains_key(&1));
                drop(replacement);
                assert_eq!(*owner.observer.active.lock().unwrap(), 0);
            }
        }

        #[test]
        fn probe_release_requires_idle_age_and_expired_backoff() {
            for outcome in [Outcome::Neutral, Outcome::Verified, Outcome::PeerFailure] {
                let config = Config {
                    capacity: 1,
                    backoff: Duration::from_secs(3),
                    retire_after: Duration::from_secs(2),
                    ..config()
                };
                let owner = Adaptive::new(config, Counts::default(), now).unwrap();
                let failed = owner.acquire(&1).unwrap();
                failed.observe(Outcome::PeerFailure);
                drop(failed);
                advance(config.backoff);
                let probe = owner.acquire(&1).unwrap();
                probe.observe(outcome);
                advance(config.backoff + config.retire_after);
                assert!(matches!(owner.acquire(&2), Err(Error::Overloaded)));
                drop(probe);
                assert!(matches!(owner.acquire(&2), Err(Error::Overloaded)));
                advance(config.retire_after - Duration::from_nanos(1));
                assert!(matches!(owner.acquire(&2), Err(Error::Overloaded)));
                advance(Duration::from_nanos(1));
                if outcome != Outcome::Verified {
                    assert!(matches!(owner.acquire(&2), Err(Error::Overloaded)));
                    assert!(matches!(owner.acquire(&1), Err(Error::Unavailable)));
                    advance(config.backoff - config.retire_after);
                }
                assert!(owner.acquire(&2).is_ok());
            }
        }

        #[test]
        fn acquisition_and_drop_preserve_recovery_throttle() {
            let config = Config {
                backoff: Duration::ZERO,
                recovery: Duration::from_secs(10),
                ..config()
            };
            let owner = Adaptive::new(config, Counts::default(), now).unwrap();
            let failed = owner.acquire(&1).unwrap();
            failed.observe(Outcome::PeerFailure);
            drop(failed);
            let updated = now();
            advance(config.recovery / 2);
            let probe = owner.acquire(&1).unwrap();
            probe.observe(Outcome::Verified);
            drop(probe);
            assert_eq!(owner.state.lock().unwrap().peers[&1].updated, updated);
            assert_eq!(owner.state.lock().unwrap().peers[&1].limit, 2);
            advance(config.recovery / 2);
            let work = owner.acquire(&1).unwrap();
            work.observe(Outcome::Verified);
            drop(work);
            assert_eq!(owner.state.lock().unwrap().peers[&1].limit, 3);
            let updated = now();
            advance(config.recovery - Duration::from_nanos(1));
            let early = owner.acquire(&1).unwrap();
            early.observe(Outcome::Verified);
            drop(early);
            assert_eq!(owner.state.lock().unwrap().peers[&1].updated, updated);
            assert_eq!(owner.state.lock().unwrap().peers[&1].limit, 3);
            advance(Duration::from_nanos(1));
            let ready = owner.acquire(&1).unwrap();
            ready.observe(Outcome::Verified);
            assert_eq!(owner.state.lock().unwrap().peers[&1].limit, 4);
        }

        #[test]
        fn zero_and_maximum_idle_age_preserve_live_ownership() {
            for retire_after in [Duration::ZERO, Duration::MAX] {
                let owner = Adaptive::new(
                    Config {
                        capacity: 1,
                        retire_after,
                        ..config()
                    },
                    Counts::default(),
                    now,
                )
                .unwrap();
                let work = owner.acquire(&1).unwrap();
                advance(Duration::from_secs(120));
                assert!(matches!(owner.acquire(&2), Err(Error::Overloaded)));
                drop(work);
                if retire_after.is_zero() {
                    assert!(owner.acquire(&2).is_ok());
                } else {
                    assert!(matches!(owner.acquire(&2), Err(Error::Overloaded)));
                    assert!(owner.acquire(&1).is_ok());
                }
            }
        }
    }

    /// Only sufficiently old, idle, eligible peer records may be retired.
    #[test]
    fn capacity_preserves_live_work_and_stale_backoff_then_retires_idle() {
        let owner = Adaptive::new(config(), Counts::default(), Instant::now).unwrap();
        let one = owner.acquire(&1).unwrap();
        let two = owner.acquire(&2).unwrap();
        assert!(matches!(owner.acquire(&3), Err(Error::Overloaded)));
        one.observe(Outcome::PeerFailure);
        drop(one);
        owner
            .state
            .lock()
            .unwrap()
            .peers
            .get_mut(&1)
            .unwrap()
            .idle_since = Some(Instant::now() - Duration::from_secs(61));
        assert!(matches!(owner.acquire(&3), Err(Error::Overloaded)));
        assert!(owner.state.lock().unwrap().peers.contains_key(&1));
        owner.state.lock().unwrap().peers.get_mut(&1).unwrap().retry =
            Some(Deadline::At(Instant::now()));
        let probe = owner.acquire(&1).unwrap();
        drop(probe);
        assert!(!owner.available(&1));
        assert!(matches!(owner.acquire(&3), Err(Error::Overloaded)));
        drop(two);
        owner
            .state
            .lock()
            .unwrap()
            .peers
            .get_mut(&2)
            .unwrap()
            .idle_since = Some(Instant::now() - Duration::from_secs(61));
        assert!(owner.acquire(&3).is_ok());
        assert_eq!(owner.state.lock().unwrap().peers.len(), 2);
    }

    /// Reject invalid geometry and enforce aggregate and per-key caps.
    #[test]
    fn validation_and_caps() {
        for (total, per_key, capacity) in [(0, 1, 1), (1, 0, 1), (1, 2, 1), (1, 1, 0)] {
            assert!(matches!(
                Adaptive::<u8, _>::new(
                    Config {
                        total,
                        per_key,
                        capacity,
                        ..config()
                    },
                    Counts::default(),
                    Instant::now
                ),
                Err(Error::InvalidInput)
            ));
        }
        let owner = Adaptive::new(
            Config {
                total: 2,
                per_key: 1,
                ..config()
            },
            Counts::default(),
            Instant::now,
        )
        .unwrap();
        let one = owner.acquire(&1).unwrap();
        assert!(matches!(owner.acquire(&1), Err(Error::Overloaded)));
        let two = owner.acquire(&2).unwrap();
        assert!(matches!(owner.acquire(&3), Err(Error::Overloaded)));
        one.observe(Outcome::Neutral);
        drop((one, two));
        assert_eq!(*owner.observer.active.lock().unwrap(), 0);
    }

    /// Recovery saturates even when limits span the machine word.
    #[test]
    fn full_width_limits_recover_without_overflow() {
        let owner = Adaptive::new(
            Config {
                total: usize::MAX,
                per_key: usize::MAX,
                recovery: Duration::ZERO,
                ..config()
            },
            Counts::default(),
            Instant::now,
        )
        .unwrap();
        let permit = owner.acquire(&()).unwrap();
        permit.observe(Outcome::Verified);
        assert_eq!(owner.state.lock().unwrap().peers[&()].limit, usize::MAX);
    }
}
