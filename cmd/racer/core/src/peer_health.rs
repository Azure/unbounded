//! Worker-local health of each peer: one table that holds, per peer, its circuit (consecutive
//! failures and the retry backoff that keeps new work away), its adaptive concurrency limit, and
//! its [`Watch`] for silence.
//!
//! A peer with failures is retried only by one exclusive probe at a time, once its backoff
//! elapses. A failure halves the peer's limit; verified successes raise it again by one slot per
//! `limit` completions or per `recovery` interval. Every admission carries the generation it saw,
//! so evidence from work admitted before a failure never counts again.
//!
//! The table is bounded. Entries keep insertion order, so pings and eviction go oldest first and
//! iteration is deterministic. An entry that holds no state is dropped at once; when the table is
//! full, the oldest entry with no admitted work is evicted.

use crate::backoff::Backoff;
use crate::flow::{Deadline, Error, Result};
use crate::liveness::{Timing, Watch};
use indexmap::IndexMap;
use std::hash::{BuildHasher, Hash};
use std::time::{Duration, Instant};

/// Concurrency limits of one worker's peer traffic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Cap on admitted work across every peer.
    pub total: usize,
    /// Cap on admitted work for one peer before failures reduce it.
    pub per_peer: usize,
    /// Longest interval between one-slot recoveries of a reduced limit after verified successes.
    pub recovery: Duration,
}

impl Limits {
    /// No concurrency limits: only circuits and silence apply.
    pub const UNBOUNDED: Self = Self {
        total: usize::MAX,
        per_peer: usize::MAX,
        recovery: Duration::from_secs(1),
    };
}

/// Evidence about a peer from one piece of admitted work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Authenticated successful work: closes the circuit and recovers the limit.
    Verified,
    /// The peer answered without doing the work (a authenticated overload): closes the circuit only.
    Answered,
    /// A failure attributable to the peer itself.
    PeerFailure,
    /// No evidence about the peer.
    Neutral,
}

/// One admission. Return it with [`PeerHealth::release`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub struct Admit {
    generation: u64,
    probe: bool,
}

impl Admit {
    /// Whether this is the exclusive probe of a peer with failures.
    pub fn probe(self) -> bool {
        self.probe
    }
}

struct Entry<P> {
    /// Consecutive failures; zero when the circuit is closed.
    failures: u32,
    /// When a peer with failures may be probed.
    retry_at: Deadline,
    /// An exclusive probe is admitted.
    probing: bool,
    active: usize,
    limit: usize,
    /// Verified completions since the limit last changed.
    credit: usize,
    /// When the limit last changed.
    updated: Instant,
    /// Advanced by every failure.
    generation: u64,
    watch: Option<Watch<P>>,
}

impl<P: Clone> Entry<P> {
    fn new(limits: Limits, now: Instant) -> Self {
        Self {
            failures: 0,
            retry_at: Deadline::At(now),
            probing: false,
            active: 0,
            limit: limits.per_peer,
            credit: 0,
            updated: now,
            generation: 0,
            watch: None,
        }
    }

    fn circuit_open(&self, now: Instant) -> bool {
        self.failures > 0 && (self.probing || !self.retry_at.elapsed(now))
    }

    fn idle(&self) -> bool {
        self.active == 0 && !self.probing
    }

    fn settled(&self, limits: Limits, timing: Timing, now: Instant) -> bool {
        self.idle()
            && self.failures == 0
            && self.limit >= limits.per_peer
            && self.watch.as_ref().is_none_or(|w| w.settled(timing, now))
    }
}

/// Bounded health of every peer one worker talks to. `P` is what a silence ping carries.
pub struct PeerHealth<K, P = ()> {
    capacity: usize,
    limits: Limits,
    backoff: Backoff,
    timing: Timing,
    active: usize,
    entries: IndexMap<K, Entry<P>>,
}

impl<K: Eq + Hash + Clone, P: Clone> PeerHealth<K, P> {
    /// Retry backoff of a peer with failures.
    pub const BACKOFF: Backoff = Backoff::REMOTE;

    pub fn new(capacity: usize, limits: Limits, timing: Timing) -> Self {
        Self {
            capacity: capacity.max(1),
            limits,
            backoff: Self::BACKOFF,
            timing,
            active: 0,
            entries: IndexMap::new(),
        }
    }

    pub fn limits(&self) -> Limits {
        self.limits
    }

    /// Replace the limits. Existing peers keep their current limit, capped by the new one.
    pub fn set_limits(&mut self, limits: Limits) {
        self.limits = limits;
        for entry in self.entries.values_mut() {
            entry.limit = entry.limit.min(limits.per_peer);
        }
    }

    pub fn timing(&self) -> Timing {
        self.timing
    }

    /// Replace silence timing and forget every peer's silence.
    pub fn set_timing(&mut self, timing: Timing) {
        self.timing = timing;
        for entry in self.entries.values_mut() {
            entry.watch = None;
        }
    }

    /// Tracked peers.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn contains(&self, key: &K) -> bool {
        self.entries.contains_key(key)
    }

    /// Admitted work across every peer.
    pub fn active(&self) -> usize {
        self.active
    }

    /// The delay before probing a peer after `failures` consecutive failures.
    pub fn backoff(&self, key: &K, failures: u32) -> Duration {
        let seed =
            std::hash::BuildHasherDefault::<std::hash::DefaultHasher>::default().hash_one(key);
        self.backoff.jittered(failures, seed)
    }

    /// Admit work for `key`, or the exclusive probe of a peer whose backoff elapsed.
    /// [`Error::Overloaded`] when a limit or the table is full; [`Error::Unavailable`] when the
    /// peer's circuit is open.
    pub fn acquire(&mut self, key: &K, now: Instant) -> Result<Admit> {
        if self.active >= self.limits.total {
            return Err(Error::Overloaded);
        }
        let entry = self.entry(key, now)?;
        if entry.circuit_open(now) {
            return Err(Error::Unavailable);
        }
        if entry.active >= entry.limit {
            return Err(Error::Overloaded);
        }
        let probe = entry.failures > 0;
        entry.probing |= probe;
        entry.active += 1;
        let generation = entry.generation;
        self.active += 1;
        Ok(Admit { generation, probe })
    }

    /// Return an admission. A probe that `sent` traffic and did not close the circuit renews its
    /// backoff; one that sent nothing leaves the peer eligible.
    pub fn release(&mut self, key: &K, admit: Admit, sent: bool, now: Instant) {
        let Some(failures) = self.entries.get(key).map(|e| e.failures) else {
            return;
        };
        let retry_at = Deadline::after(now, self.backoff(key, failures));
        let entry = self.entries.get_mut(key).expect("entry checked above");
        entry.active = entry.active.saturating_sub(1);
        self.active = self.active.saturating_sub(1);
        if admit.probe {
            entry.probing = false;
            if sent && failures > 0 {
                entry.retry_at = retry_at;
            }
        }
        self.prune(key, now);
    }

    /// Apply evidence from admitted work. Evidence from work admitted before the peer's latest
    /// failure is ignored.
    pub fn observe(&mut self, key: &K, admit: Admit, outcome: Outcome, now: Instant) {
        let limits = self.limits;
        if self
            .entries
            .get(key)
            .is_none_or(|e| e.generation != admit.generation)
        {
            return;
        }
        if outcome == Outcome::PeerFailure {
            self.fail(key, now);
            return;
        }
        let entry = self.entries.get_mut(key).expect("entry checked above");
        match outcome {
            Outcome::PeerFailure => {}
            Outcome::Answered => entry.failures = 0,
            Outcome::Verified => {
                entry.failures = 0;
                if entry.limit < limits.per_peer {
                    entry.credit = entry.credit.saturating_add(1);
                    if entry.credit >= entry.limit
                        || now.saturating_duration_since(entry.updated) >= limits.recovery
                    {
                        entry.limit += 1;
                        entry.credit = 0;
                        entry.updated = now;
                    }
                }
            }
            Outcome::Neutral => {}
        }
    }

    /// Record a failure of `key` outside admitted work.
    pub fn failure(&mut self, key: &K, now: Instant) -> Result<()> {
        self.entry(key, now)?;
        self.fail(key, now);
        Ok(())
    }

    /// Record a success of `key` outside admitted work: closes its circuit.
    pub fn success(&mut self, key: &K, now: Instant) {
        if let Some(entry) = self.entries.get_mut(key) {
            entry.failures = 0;
            self.prune(key, now);
        }
    }

    /// Whether new work for `key` may be admitted now, ignoring limits and silence. A hint only.
    pub fn available(&self, key: &K, now: Instant) -> bool {
        self.entries.get(key).is_none_or(|e| !e.circuit_open(now))
    }

    /// Consecutive failures of `key`.
    pub fn failures(&self, key: &K) -> u32 {
        self.entries.get(key).map_or(0, |e| e.failures)
    }

    /// Current concurrency limit of `key`.
    pub fn limit(&self, key: &K) -> usize {
        self.entries
            .get(key)
            .map_or(self.limits.per_peer, |e| e.limit)
    }

    /// Forget every idle peer `keep` rejects. Peers with admitted work stay until it returns.
    pub fn retain(&mut self, mut keep: impl FnMut(&K) -> bool) {
        self.entries.retain(|key, entry| !entry.idle() || keep(key));
    }

    /// An exchange for `subject` sent to `peer` at `sent` ended unanswered at `now`. Returns
    /// whether a ping is wanted now (after `needed` such exchanges).
    pub fn timed_out(
        &mut self,
        peer: &K,
        subject: P,
        sent: Instant,
        now: Instant,
        needed: u32,
    ) -> bool {
        let timing = self.timing;
        if now.saturating_duration_since(sent) < timing.min_wait() {
            return false;
        }
        let Ok(entry) = self.entry(peer, now) else {
            return false;
        };
        match &mut entry.watch {
            Some(watch) => watch.timed_out(timing, subject, now, needed),
            watch @ None => watch
                .insert(Watch::timed_out_first(subject, now, needed))
                .wants(),
        }
    }

    /// `peer` authenticated an `Overloaded`: alive but busy, so readers visit it last for the quiet
    /// time. Otherwise a retried read repeats the same deterministic walk and is shed again.
    pub fn shed(&mut self, peer: &K, subject: P, now: Instant) {
        let timing = self.timing;
        if let Ok(entry) = self.entry(peer, now) {
            entry
                .watch
                .get_or_insert_with(|| Watch::quiet(subject, now))
                .shed(timing, now);
        }
    }

    /// Mark a ping to `peer` sent.
    pub fn start_ping(&mut self, peer: &K, now: Instant) {
        if let Some(watch) = self.watch_mut(peer) {
            watch.start_ping(now);
        }
    }

    /// Up to `max` peers to ping now, oldest first, marked as pinging.
    pub fn due_pings(&mut self, now: Instant, max: usize) -> Vec<(K, P)> {
        let timing = self.timing;
        self.entries
            .iter_mut()
            .filter_map(|(key, entry)| {
                let watch = entry.watch.as_mut()?;
                watch
                    .due(timing, now)
                    .then(|| (key.clone(), watch.take_ping(now)))
            })
            .take(max)
            .collect()
    }

    /// Record a [`ping_verdict`](crate::liveness::ping_verdict). Returns whether `peer` became
    /// silent.
    pub fn ping_result(&mut self, peer: &K, answered: Option<bool>, now: Instant) -> bool {
        let timing = self.timing;
        self.watch_mut(peer)
            .is_some_and(|watch| watch.ping_result(timing, answered, now))
    }

    /// `peer` answered: clear its silence evidence and quiet it. Untracked peers get no watch.
    pub fn answered(&mut self, peer: &K, now: Instant) {
        let timing = self.timing;
        if let Some(watch) = self.watch_mut(peer) {
            watch.answered(timing, now);
        }
    }

    /// Whether readers should visit `peer` after a page's other owners.
    pub fn unanswered(&self, peer: &K, now: Instant) -> bool {
        self.watch(peer).is_some_and(|w| w.unanswered(now))
    }

    /// Whether `peer` is silent: requests for it fail at once.
    pub fn silent(&self, peer: &K, now: Instant) -> bool {
        self.watch(peer).is_some_and(|w| w.silent(now))
    }

    pub fn silent_peers(&self, now: Instant) -> impl Iterator<Item = &K> {
        self.entries
            .iter()
            .filter(move |(_, e)| e.watch.as_ref().is_some_and(|w| w.silent(now)))
            .map(|(key, _)| key)
    }

    fn watch(&self, peer: &K) -> Option<&Watch<P>> {
        self.entries.get(peer)?.watch.as_ref()
    }

    fn watch_mut(&mut self, peer: &K) -> Option<&mut Watch<P>> {
        self.entries.get_mut(peer)?.watch.as_mut()
    }

    fn fail(&mut self, key: &K, now: Instant) {
        let delay = |failures| self.backoff(key, failures);
        let Some(failures) = self.entries.get(key).map(|e| e.failures.saturating_add(1)) else {
            return;
        };
        let retry_at = Deadline::after(now, delay(failures));
        let entry = self.entries.get_mut(key).expect("entry checked above");
        entry.failures = failures;
        entry.retry_at = retry_at;
        entry.limit = (entry.limit / 2).max(1);
        entry.credit = 0;
        entry.updated = now;
        entry.generation = entry.generation.wrapping_add(1);
    }

    /// The entry for `key`, inserted if missing; [`Error::Overloaded`] when the table is full of
    /// peers with admitted work.
    fn entry(&mut self, key: &K, now: Instant) -> Result<&mut Entry<P>> {
        if !self.entries.contains_key(key) {
            self.make_room(now)?;
            self.entries
                .insert(key.clone(), Entry::new(self.limits, now));
        }
        Ok(self.entries.get_mut(key).expect("entry present"))
    }

    fn make_room(&mut self, now: Instant) -> Result<()> {
        if self.entries.len() < self.capacity {
            return Ok(());
        }
        let (limits, timing) = (self.limits, self.timing);
        self.entries.retain(|_, e| !e.settled(limits, timing, now));
        if self.entries.len() < self.capacity {
            return Ok(());
        }
        let oldest = self
            .entries
            .values()
            .position(Entry::idle)
            .ok_or(Error::Overloaded)?;
        self.entries.shift_remove_index(oldest);
        Ok(())
    }

    fn prune(&mut self, key: &K, now: Instant) {
        if self
            .entries
            .get(key)
            .is_some_and(|e| e.settled(self.limits, self.timing, now))
        {
            self.entries.shift_remove(key);
        }
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)] // Tests build instants to feed the API.
mod tests;
