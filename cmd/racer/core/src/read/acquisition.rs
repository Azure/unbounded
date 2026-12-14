//! The effects and inputs of [`Fill`], and how it turns each walk step into effects: rankings
//! to compute, probes to send, answers to validate, origin fetches and publication.

use super::effect::{EffectId, EffectIds, Stale};
use super::walk::{
    Action, ArrayVec, Event, Evidence, Fill, MAX_HANDOFF, Notes, Probe, Ranked, Ranking,
    RemainingEnd, Reply,
};
use super::{AcquisitionBudget, Error, ProbeOutcome, Source};
use std::time::Instant;

/// Which part of the acquisition runs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Phase {
    /// The candidate walk.
    Walk,
    /// This owner fetches from origin.
    Origin,
    /// The copy-only walk after an origin version miss.
    Remaining,
}

/// The ranking an origin fetch is authorized by.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Authority {
    pub version: u64,
    pub owners: ArrayVec<u32, MAX_HANDOFF>,
    pub rank: usize,
}

/// What the interpreter ranks for [`Io::Rank`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RankBasis<R, M> {
    /// The caller's own ranking: recompute it and fail with `IncompatibleMembership` when it
    /// differs (public rankings are not authority).
    Verify(R),
    /// The membership a refresh adopted.
    Latest(M),
    /// Membership `version` (version - 1 of the walked one), as positions in the walked one.
    /// Return the recent membership in [`RankAnswer::recent`] when this node is a member of it.
    Previous { version: u64 },
    /// The previous membership a stale fallback walks.
    Fallback(M),
}

/// The interpreter's answer to [`Io::Rank`].
#[derive(Clone, Debug)]
pub struct RankAnswer<R, M> {
    pub ranked: Ranked,
    /// The ranking (`Verify`, `Latest`, `Fallback`).
    pub ranking: Option<R>,
    /// `Previous`: version - 1 while recent and listing this node.
    pub recent: Option<M>,
}

/// An effect of a running acquisition that the interpreter performs ([`Effect::Io`]), as opposed
/// to the [`Effect::Report`]s and [`Effect::Done`] the owner consumes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Io<R, M, A> {
    /// Rank the page; answer [`Input::Ranked`].
    Rank {
        id: EffectId,
        ranking: Ranking,
        basis: RankBasis<R, M>,
    },
    /// Report the newest adopted membership and version - 1 of `version` when recent and listing
    /// this node; answer [`Input::Membership`].
    Refresh { id: EffectId, version: u64 },
    /// Send `probe` to member position `dest` of `version` on
    /// [`Fill::request_budget`]; answer [`Input::Replied`].
    Send {
        id: EffectId,
        probe: Probe,
        dest: u32,
        version: u64,
    },
    /// Validate the payload of the answer; answer [`Input::Validated`]. A usable copy is kept by
    /// the interpreter.
    Validate { id: EffectId, answer: A },
    /// Send copy-only probes to `targets`, each on its own granted budget; answer
    /// [`Input::Batched`].
    Batch {
        id: EffectId,
        version: u64,
        targets: Vec<u32>,
        remaining_opportunities: u32,
    },
    /// Wake at `until`; answer [`Input::Timer`].
    Sleep { id: EffectId, until: Instant },
    /// Fetch the page from origin under `authority`; answer [`Input::Origin`].
    Origin { id: EffectId, authority: Authority },
    /// Publish the held page; answer [`Input::Published`].
    Publish { id: EffectId, source: Source },
}

impl<R, M, A> Effect<R, M, A> {
    /// Split an effect into what the interpreter performs and what the owner consumes.
    pub fn split(self) -> Result<Io<R, M, A>, Terminal> {
        match self {
            Effect::Io(io) => Ok(io),
            Effect::Report(report) => Err(Terminal::Report(report)),
            Effect::Done(done) => Err(Terminal::Done(done)),
        }
    }
}

/// The effects of an acquisition its owner consumes instead of performing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Terminal {
    Report(Report),
    Done(Done),
}

/// One external effect.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Effect<R, M, A> {
    /// I/O the interpreter performs and answers.
    Io(Io<R, M, A>),
    /// Observations for counters and shared health state; no answer.
    Report(Report),
    /// The acquisition ended. The interpreter's held page is the result on `Ok`.
    Done(Done),
}

/// What an [`Effect::Report`] tells the interpreter.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Report {
    /// What one walk step showed about the probe it answered, sent to `dest` of `version` at
    /// `sent`. The remaining-copy walk reports none.
    Evidence {
        evidence: Evidence,
        dest: u32,
        version: u64,
        sent: Instant,
    },
}

/// How the acquisition ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Done {
    pub result: Result<Source, Error>,
    pub phase: Phase,
    /// The walk ran out of candidates (`Notes::EXHAUSTED`).
    pub exhausted: bool,
    /// The last walk could not fund a probe.
    pub funding: bool,
    pub remaining: Option<RemainingEnd>,
    /// The final step's evidence notes ([`Notes`]).
    pub notes: u16,
}

/// One completion or external event.
#[derive(Clone, Debug)]
pub enum Input<R, M, A> {
    /// The local tiers were checked; the interpreter holds the page when `local_hit`.
    Start { local_hit: bool },
    Ranked {
        id: EffectId,
        result: Result<RankAnswer<R, M>, Error>,
    },
    Membership {
        id: EffectId,
        latest: Result<Option<(u64, M)>, Error>,
        recent_previous: Option<M>,
    },
    /// The probe's reply. `answer` must be present for [`Reply::Answer`]; `Reply::Failed::sent`
    /// is false only when the request never left this node.
    Replied {
        id: EffectId,
        reply: Reply,
        answer: Option<A>,
    },
    /// `Ok(None)`: the interpreter now holds a usable copy.
    Validated {
        id: EffectId,
        result: Result<Option<ProbeOutcome>, Error>,
    },
    /// `Ok(true)`: the interpreter now holds a validated copy.
    Batched {
        id: EffectId,
        result: Result<bool, Error>,
    },
    Timer {
        id: EffectId,
        result: Result<(), Error>,
    },
    /// `Ok`: the interpreter now holds the origin page.
    Origin {
        id: EffectId,
        result: Result<(), Error>,
    },
    Published {
        id: EffectId,
        result: Result<(), Error>,
    },
    /// The caller's scope ended.
    Cancel(Error),
}

impl<R, M, A> Input<R, M, A> {
    fn id(&self) -> Option<EffectId> {
        match self {
            Input::Start { .. } | Input::Cancel(_) => None,
            Input::Ranked { id, .. }
            | Input::Membership { id, .. }
            | Input::Replied { id, .. }
            | Input::Validated { id, .. }
            | Input::Batched { id, .. }
            | Input::Timer { id, .. }
            | Input::Origin { id, .. }
            | Input::Published { id, .. } => Some(*id),
        }
    }
}

/// A ranking with the facts the walk took from it.
#[derive(Clone, Debug)]
pub(crate) struct Held<R> {
    version: u64,
    owners: ArrayVec<u32, MAX_HANDOFF>,
    rank: Option<usize>,
    value: R,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Awaiting {
    Rank(Ranking),
    Refresh,
    Send,
    Validate,
    Batch,
    Sleep,
    Origin,
    Publish,
}

/// Whether `input` is the kind of answer `kind` waits for.
fn answers<R, M, A>(kind: Awaiting, input: &Input<R, M, A>) -> bool {
    matches!(
        (kind, input),
        (Awaiting::Rank(_), Input::Ranked { .. })
            | (Awaiting::Refresh, Input::Membership { .. })
            | (Awaiting::Send, Input::Replied { .. })
            | (Awaiting::Validate, Input::Validated { .. })
            | (Awaiting::Batch, Input::Batched { .. })
            | (Awaiting::Sleep, Input::Timer { .. })
            | (Awaiting::Origin, Input::Origin { .. })
            | (Awaiting::Publish, Input::Published { .. })
    )
}

impl<R: Clone, M, A> Fill<R, M, A> {
    pub fn phase(&self) -> Phase {
        self.phase
    }

    /// The walked ranking.
    pub fn current(&self) -> Option<&R> {
        self.current.as_ref().map(|held| &held.value)
    }

    /// Version - 1 while recent and listing this node, after a `Previous` ranking.
    pub fn previous(&self) -> Option<&M> {
        self.recent_previous.as_ref()
    }

    pub fn authority(&self) -> Option<&Authority> {
        self.authority.as_ref()
    }

    /// The effect the machine waits for.
    pub fn pending(&self) -> Option<EffectId> {
        self.pending.map(|(id, _)| id)
    }

    pub fn done(&self) -> Option<Done> {
        self.done
    }

    /// Feed one input; effects are appended to `out`. An input for an effect the machine is not
    /// waiting for is refused without a state change.
    pub fn on(
        &mut self,
        input: Input<R, M, A>,
        budget: &mut AcquisitionBudget,
        now: Instant,
        ids: &mut EffectIds,
        out: &mut Vec<Effect<R, M, A>>,
    ) -> Result<(), Stale> {
        if self.done.is_some() {
            return Err(Stale(input.id().unwrap_or_default()));
        }
        let kind = match (input.id(), self.pending) {
            (Some(id), Some((pending, kind))) if id == pending => Some(kind),
            (Some(id), _) => return Err(Stale(id)),
            (None, _) => None,
        };
        if let Some(kind) = kind
            && !answers(kind, &input)
        {
            return Err(Stale(input.id().unwrap_or_default()));
        }
        if matches!(input, Input::Start { .. }) {
            if self.started {
                return Err(Stale(EffectId::default()));
            }
            self.started = true;
        }
        self.pending = None;
        let event = match input {
            Input::Start { local_hit } => Event::Start { local_hit },
            Input::Cancel(error) => Event::Abort(error),
            Input::Ranked { result, .. } => {
                let Some(Awaiting::Rank(ranking)) = kind else {
                    unreachable!("checked by answers()");
                };
                Event::Ranked(self.hold_ranking(ranking, result))
            }
            Input::Membership {
                latest,
                recent_previous,
                ..
            } => match latest {
                Err(error) => Event::Abort(error),
                Ok(latest) => {
                    let version = latest.as_ref().map(|(v, _)| *v);
                    self.latest_membership = latest.map(|(_, m)| m);
                    let previous_recent_member = recent_previous.is_some();
                    self.stale_previous = recent_previous;
                    Event::Membership {
                        latest: version,
                        previous_recent_member,
                    }
                }
            },
            Input::Replied { reply, answer, .. } => {
                self.answer = answer;
                Event::Reply(reply)
            }
            Input::Validated { result, .. } => {
                if matches!(result, Ok(None)) {
                    self.copy = true;
                }
                Event::Validated(result)
            }
            Input::Batched { result, .. } => match result {
                Ok(copy) => {
                    self.copy |= copy;
                    Event::BatchDone { copy }
                }
                Err(error) => Event::Abort(error),
            },
            Input::Timer { result, .. } => match result {
                Ok(()) => Event::Timer,
                Err(error) => Event::Abort(error),
            },
            Input::Origin { result, .. } => {
                if result.is_ok() {
                    self.copy = true;
                }
                Event::Origin(result)
            }
            Input::Published { result, .. } => Event::Published(result),
        };
        self.advance(event, budget, now, ids, out);
        Ok(())
    }

    fn hold_ranking(
        &mut self,
        ranking: Ranking,
        result: Result<RankAnswer<R, M>, Error>,
    ) -> Result<Ranked, Error> {
        let answer = result?;
        let ranked = answer.ranked;
        match ranking {
            Ranking::Current | Ranking::Fallback => {
                if ranked.owners.is_empty() {
                    return Err(Error::IncompatibleMembership);
                }
                let value = answer.ranking.ok_or(Error::Internal)?;
                let held = Held {
                    version: ranked.version,
                    owners: ranked.owners.clone(),
                    rank: ranked.rank,
                    value,
                };
                if ranking == Ranking::Current {
                    self.current = Some(held);
                    self.recent_previous = None;
                } else {
                    self.fallback = Some(held);
                }
            }
            Ranking::Previous => self.recent_previous = answer.recent,
            Ranking::Authority => {}
        }
        Ok(ranked)
    }

    fn advance(
        &mut self,
        mut event: Event,
        budget: &mut AcquisitionBudget,
        now: Instant,
        ids: &mut EffectIds,
        out: &mut Vec<Effect<R, M, A>>,
    ) {
        loop {
            let (action, evidence) = self.step(event, budget, now);
            // The walk took the previous membership's ranking.
            if self
                .fallback
                .as_ref()
                .is_some_and(|held| held.version == self.version)
            {
                self.current = self.fallback.take();
            }
            if evidence.notes & Notes::REMAINING != 0 {
                self.phase = Phase::Remaining;
            }
            if self.phase != Phase::Remaining
                && evidence != Evidence::default()
                && let Some(held) = &self.current
            {
                out.push(Effect::Report(Report::Evidence {
                    evidence,
                    dest: self.dest,
                    version: held.version,
                    sent: self.sent,
                }));
            }
            let next = match action {
                Action::Rank { ranking, version } => match self.rank_basis(ranking, version) {
                    Ok(Some(basis)) => {
                        let id = self.expect(ids, Awaiting::Rank(ranking));
                        out.push(Effect::Io(Io::Rank { id, ranking, basis }));
                        return;
                    }
                    // The authority ranking needs no IO, but not past the read's deadline.
                    Ok(None) if now >= budget.deadline() => {
                        Event::Ranked(Err(Error::DeadlineExceeded))
                    }
                    Ok(None) => Event::Ranked(Ok(self.authority_ranking())),
                    Err(error) => Event::Ranked(Err(error)),
                },
                Action::Refresh => {
                    let version = self.walked_version();
                    let id = self.expect(ids, Awaiting::Refresh);
                    out.push(Effect::Io(Io::Refresh { id, version }));
                    return;
                }
                Action::Probe(probe) => {
                    let dest = self.dest(&probe);
                    self.dest = dest;
                    self.sent = now;
                    let version = self.version;
                    let id = self.expect(ids, Awaiting::Send);
                    out.push(Effect::Io(Io::Send {
                        id,
                        probe,
                        dest,
                        version,
                    }));
                    return;
                }
                Action::Validate => match self.answer.take() {
                    Some(answer) => {
                        let id = self.expect(ids, Awaiting::Validate);
                        out.push(Effect::Io(Io::Validate { id, answer }));
                        return;
                    }
                    // An answer reported without its payload cannot be used.
                    None => Event::Validated(Err(Error::Internal)),
                },
                Action::Batch {
                    first,
                    count,
                    remaining_opportunities,
                } => {
                    let targets = self.handoff[first..first + count].to_vec();
                    let version = self.version;
                    let id = self.expect(ids, Awaiting::Batch);
                    out.push(Effect::Io(Io::Batch {
                        id,
                        version,
                        targets,
                        remaining_opportunities,
                    }));
                    return;
                }
                Action::Wait(wait) => {
                    let id = self.expect(ids, Awaiting::Sleep);
                    out.push(Effect::Io(Io::Sleep {
                        id,
                        until: now + wait,
                    }));
                    return;
                }
                Action::Origin { rank } => {
                    let held = self.current.as_ref().expect("a ranked walk");
                    let authority = Authority {
                        version: held.version,
                        owners: held.owners.clone(),
                        rank,
                    };
                    self.phase = Phase::Origin;
                    self.authority = Some(authority.clone());
                    // A walk-only acquisition hands the authority to its caller, who funds the
                    // origin attempt.
                    if !self.config.walk_only
                        && let Err(error) = budget.begin_attempt(now, self.config.scope)
                    {
                        self.finish(Err(error), evidence, budget, now, out);
                        return;
                    }
                    let id = self.expect(ids, Awaiting::Origin);
                    out.push(Effect::Io(Io::Origin {
                        id,
                        authority: authority.clone(),
                    }));
                    return;
                }
                Action::Publish(source) => {
                    if !self.copy {
                        Event::Published(Err(Error::Internal))
                    } else {
                        let id = self.expect(ids, Awaiting::Publish);
                        out.push(Effect::Io(Io::Publish { id, source }));
                        return;
                    }
                }
                Action::Done(result) => {
                    let result = match result {
                        Ok(Source::Local) => Ok(Source::Local),
                        Ok(_) if !self.copy => Err(Error::Internal),
                        result => result,
                    };
                    self.finish(result, evidence, budget, now, out);
                    return;
                }
                // One effect is outstanding at a time, so the walk never idles here.
                Action::Idle => Event::Abort(Error::Internal),
            };
            event = next;
        }
    }

    fn walked_version(&self) -> u64 {
        self.current.as_ref().map_or(self.version, |h| h.version)
    }

    fn expect(&mut self, ids: &mut EffectIds, kind: Awaiting) -> EffectId {
        let id = ids.allocate();
        self.pending = Some((id, kind));
        id
    }

    /// What to rank for `ranking`; `Ok(None)` when the machine answers itself.
    fn rank_basis(
        &mut self,
        ranking: Ranking,
        version: Option<u64>,
    ) -> Result<Option<RankBasis<R, M>>, Error> {
        match ranking {
            Ranking::Current => match (version, self.initial.take()) {
                (None, Some(initial)) => Ok(Some(RankBasis::Verify(initial))),
                _ => self
                    .latest_membership
                    .take()
                    .map(|m| Some(RankBasis::Latest(m)))
                    .ok_or(Error::Unavailable),
            },
            Ranking::Previous => Ok(Some(RankBasis::Previous {
                version: version.ok_or(Error::Internal)?,
            })),
            Ranking::Fallback => self
                .stale_previous
                .take()
                .map(|m| Some(RankBasis::Fallback(m)))
                .ok_or(Error::Unavailable),
            Ranking::Authority => Ok(None),
        }
    }

    /// The walked ranking again: only a ranked owner fetches.
    fn authority_ranking(&self) -> Ranked {
        match &self.current {
            Some(held) => Ranked::new(held.version, &held.owners, held.rank),
            None => Ranked::new(0, &[], None),
        }
    }

    fn finish(
        &mut self,
        result: Result<Source, Error>,
        evidence: Evidence,
        budget: &AcquisitionBudget,
        now: Instant,
        out: &mut Vec<Effect<R, M, A>>,
    ) {
        let exhausted = evidence.notes & Notes::EXHAUSTED != 0;
        let result = match result {
            // An exhausted walk or a walk-phase version miss after the deadline reports the
            // deadline, not the walk's own error.
            Err(_)
                if (evidence.notes & (Notes::EXHAUSTED | Notes::EXHAUSTED_FUNDING) != 0
                    || (self.phase == Phase::Walk && result == Err(Error::VersionUnavailable)))
                    && now >= budget.deadline() =>
            {
                Err(Error::DeadlineExceeded)
            }
            result => result,
        };
        let done = Done {
            result,
            phase: self.phase,
            exhausted,
            funding: self.funding,
            remaining: self.remaining_end,
            notes: evidence.notes,
        };
        self.pending = None;
        self.done = Some(done);
        out.push(Effect::Done(done));
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)] // Tests build instants to feed the API.
mod tests;
