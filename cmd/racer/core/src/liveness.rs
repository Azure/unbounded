//! Peer silence: a neighbor that accepts requests and never answers them.
//!
//! A timeout cannot tell a hung peer from a busy one, so it only raises a question that a ping
//! (answered `Miss` at once) settles. The sender over the last link asks, so no relay is blamed. A
//! silent peer fails its requests at once and is routed around until it answers anything; it is
//! pinged again every [`Timing::hold`]. Any answer, or a authenticated shed, quiets it for
//! [`Timing::quiet`]. Each peer's [`Watch`] lives in its
//! [`PeerHealth`](crate::peer_health::PeerHealth) entry.

use std::time::{Duration, Instant};

/// Silence pings a worker sends at once; more due pings wait for a later turn.
pub const MAX_PINGS_IN_FLIGHT: usize = 16;

/// Default time a request may go unanswered before its destination is presumed hung: half the
/// dataplane's default client request timeout.
pub const HANG_AFTER: Duration = Duration::from_secs(15);

/// How long a watch outlives its last event.
pub(crate) const SILENCE_TTL: Duration = Duration::from_secs(60);

/// Unanswered exchanges over the last link before its sender pings.
pub const LINK_TIMEOUTS: u32 = 2;

/// Unanswered probes of a page's rank 0 before the prober pings it. Two
/// failed ten times as many reads with 50 of 5,000 members hung in the sim.
pub const RANK0_TIMEOUTS: u32 = 1;

/// Never ping: an owner above rank 0 usually waited on rank 0, so its timeout
/// only demotes it ([`Watch::unanswered`]).
pub const NO_PING: u32 = u32::MAX;

/// Classify a ping: `Ok((by_peer, unavailable))` for a authenticated answer, `Err(timed_out)` for none.
/// `Some(true)` alive, `Some(false)` silent (a relay's `Unavailable` or a timeout), `None` proves
/// nothing.
pub fn ping_verdict(answer: Result<(bool, bool), bool>) -> Option<bool> {
    match answer {
        Ok((true, _)) => Some(true),
        Ok((false, true)) | Err(true) => Some(false),
        Ok((false, false)) | Err(false) => None,
    }
}

/// Silence time bounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timing {
    /// Half the client request timeout.
    pub hang_after: Duration,
    /// Time bound of one ping.
    pub ping_timeout: Duration,
}

impl Timing {
    /// Shorter exchanges (canceled reads) are not evidence.
    pub fn min_wait(self) -> Duration {
        self.hang_after / 10
    }

    /// How often a silent peer is pinged again.
    pub fn hold(self) -> Duration {
        self.hang_after.saturating_mul(2)
    }

    /// How long a peer that answered is not pinged again.
    pub fn quiet(self) -> Duration {
        self.hang_after
    }

    /// A ping whose outcome never came back is replaced after this long.
    fn stale(self) -> Duration {
        self.ping_timeout.saturating_mul(2)
    }
}

/// One peer's silence. `P` is what a ping carries.
#[derive(Clone, Debug)]
pub struct Watch<P> {
    /// What the last unanswered exchange asked for; a ping carries it.
    subject: P,
    want: bool,
    timeouts: u32,
    pinging: Option<Instant>,
    silent: bool,
    /// Next ping for a silent peer, or end of quiet for an answered one.
    next: Instant,
    busy_until: Option<Instant>,
    last: Instant,
}

impl<P: Clone> Watch<P> {
    /// A first unanswered exchange; wants a ping when one is `needed`.
    pub(crate) fn timed_out_first(subject: P, now: Instant, needed: u32) -> Self {
        Self {
            subject,
            want: needed <= 1,
            timeouts: 1,
            pinging: None,
            silent: false,
            next: now,
            busy_until: None,
            last: now,
        }
    }

    /// A watch with no evidence yet.
    pub(crate) fn quiet(subject: P, now: Instant) -> Self {
        Self {
            want: false,
            timeouts: 0,
            ..Self::timed_out_first(subject, now, u32::MAX)
        }
    }

    /// Whether a ping wanted now was asked for.
    pub(crate) fn wants(&self) -> bool {
        self.want
    }

    fn pinging(&self, timing: Timing, now: Instant) -> bool {
        self.pinging
            .is_some_and(|at| now.saturating_duration_since(at) < timing.stale())
    }

    /// Another unanswered exchange. Returns whether a ping is wanted now.
    pub(crate) fn timed_out(
        &mut self,
        timing: Timing,
        subject: P,
        now: Instant,
        needed: u32,
    ) -> bool {
        self.last = self.last.max(now);
        self.subject = subject;
        self.timeouts = self.timeouts.saturating_add(1);
        let want = !self.silent
            && !self.pinging(timing, now)
            && now >= self.next
            && self.timeouts >= needed;
        self.want |= want;
        want
    }

    /// The peer authenticated an `Overloaded`: answered, and busy for the quiet time.
    pub(crate) fn shed(&mut self, timing: Timing, now: Instant) {
        self.answered(timing, now);
        self.busy_until = Some(now + timing.quiet());
    }

    pub(crate) fn start_ping(&mut self, now: Instant) {
        self.want = false;
        self.pinging = Some(now);
    }

    /// Whether a ping is due now.
    pub(crate) fn due(&self, timing: Timing, now: Instant) -> bool {
        !self.pinging(timing, now) && (self.want || (self.silent && now >= self.next))
    }

    /// Mark a due ping sent and return what it carries.
    pub(crate) fn take_ping(&mut self, now: Instant) -> P {
        self.start_ping(now);
        self.subject.clone()
    }

    /// Record a [`ping_verdict`]. Returns whether the peer became silent.
    pub(crate) fn ping_result(
        &mut self,
        timing: Timing,
        answered: Option<bool>,
        now: Instant,
    ) -> bool {
        let Some(answered) = answered else {
            return false;
        };
        if self.pinging.take().is_none() && !answered {
            return false;
        }
        let became = !answered && !self.silent;
        if answered {
            self.timeouts = 0;
        }
        self.silent = !answered;
        self.want = false;
        self.next = now
            + if answered {
                timing.quiet()
            } else {
                timing.hold()
            };
        self.last = self.last.max(now);
        became
    }

    /// The peer answered: clear its evidence and quiet it.
    pub(crate) fn answered(&mut self, timing: Timing, now: Instant) {
        self.want = false;
        self.timeouts = 0;
        self.pinging = None;
        self.silent = false;
        self.next = self.next.max(now + timing.quiet());
        self.busy_until = None;
        self.last = self.last.max(now);
    }

    /// Whether readers should visit the peer after a page's other owners.
    pub fn unanswered(&self, now: Instant) -> bool {
        ((self.silent || self.timeouts > 0)
            && now.saturating_duration_since(self.last) <= SILENCE_TTL)
            || self.busy_until.is_some_and(|until| now < until)
    }

    /// Whether requests for the peer fail at once.
    pub fn silent(&self, now: Instant) -> bool {
        self.silent && now.saturating_duration_since(self.last) <= SILENCE_TTL
    }

    /// Whether the watch holds nothing that changes a decision at `now` or later.
    pub(crate) fn settled(&self, timing: Timing, now: Instant) -> bool {
        if self.pinging(timing, now) || self.want {
            return false;
        }
        if now.saturating_duration_since(self.last) > SILENCE_TTL {
            return true;
        }
        !self.silent
            && self.timeouts == 0
            && now >= self.next
            && self.busy_until.is_none_or(|until| now >= until)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ping_verdicts() {
        for (answer, verdict) in [
            (Ok((true, true)), Some(true)),
            (Ok((true, false)), Some(true)),
            (Ok((false, true)), Some(false)),
            (Err(true), Some(false)),
            (Ok((false, false)), None),
            (Err(false), None),
        ] {
            assert_eq!(ping_verdict(answer), verdict, "{answer:?}");
        }
    }
}
