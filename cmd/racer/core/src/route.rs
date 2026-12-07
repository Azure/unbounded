//! Route rules shared by the dataplane and `peer-wire`: every exchange is a
//! direct link from its origin to its destination.

use std::time::Instant;

/// Why a route is rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteFault {
    /// The signed deadline has passed.
    DeadlineExceeded,
    /// The route is malformed: it starts at its own destination.
    Invalid,
}

/// A route from `holder` to `destination` is live until `deadline`.
pub fn validate(deadline: Instant, now: Instant) -> Result<(), RouteFault> {
    if now >= deadline {
        return Err(RouteFault::DeadlineExceeded);
    }
    Ok(())
}

/// Link retry backoff after `failures` consecutive failures: 100 ms doubling per failure up to 20
/// s, plus `jitter` reduced to at most a quarter of the base. Callers supply `jitter`
/// deterministically per link.
pub fn link_backoff(failures: u32, jitter: u64) -> std::time::Duration {
    let base = (100u64 << failures.saturating_sub(1).min(8)).min(20_000);
    std::time::Duration::from_millis(base + jitter % (base / 4 + 1))
}

/// Failure classes the peer decisions distinguish. `Other` propagates unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    Overloaded,
    Unavailable,
    Io,
    Os,
    DeadlineExceeded,
    BadGateway,
    CorruptRecord,
    Canceled,
    HopBudgetExhausted,
    IncompatibleMembership,
    NotFound,
    VersionUnavailable,
    Unauthorized,
    OriginForbidden,
    MissingKey,
    Other,
}

/// What a node does with a verified request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hop {
    /// The signed membership is not one this node can resolve.
    StaleMembership,
    /// This node is the destination.
    Serve,
    /// The request names another destination: exchanges are direct only.
    Misdirected,
}

/// Decide the hop at `local` for a verified request.
pub fn decide_hop<N: PartialEq>(local: &N, destination: &N, membership_known: bool) -> Hop {
    if !membership_known {
        return Hop::StaleMembership;
    }
    if destination == local {
        Hop::Serve
    } else {
        Hop::Misdirected
    }
}

/// Signed response kinds a failure can turn into.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Response {
    Overloaded,
    Unavailable,
    NotFound,
    VersionUnavailable,
    OriginRejected,
    OriginForbidden,
    StaleMembership,
}

/// What a holder does when it cannot verify a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnverifiedFailure {
    /// Answer the unsigned overload head (`peer_wire::overloaded_head`): no key work and nothing
    /// from the request, so it reveals only that this holder is busy. The sender reads it as
    /// `Overloaded`: a relay signs its own `Overloaded`, a requester asks its helper.
    Overloaded,
    /// Close the connection without an answer.
    Close,
}

/// Failure table before verification. Only overload is answered; the request is unverified, so
/// every other failure (bad proof, replay, malformed route) closes the connection as before.
pub fn unverified_failure(fault: Fault) -> UnverifiedFailure {
    match fault {
        Fault::Overloaded => UnverifiedFailure::Overloaded,
        _ => UnverifiedFailure::Close,
    }
}

/// Destination failure table. `None` propagates the error unsigned.
pub fn serve_failure(fault: Fault) -> Option<Response> {
    Some(match fault {
        Fault::NotFound => Response::NotFound,
        Fault::VersionUnavailable => Response::VersionUnavailable,
        Fault::Overloaded => Response::Overloaded,
        Fault::Unauthorized => Response::OriginRejected,
        Fault::OriginForbidden => Response::OriginForbidden,
        Fault::Unavailable | Fault::Io | Fault::Os | Fault::MissingKey | Fault::CorruptRecord => {
            Response::Unavailable
        }
        _ => return None,
    })
}

/// Waiter admission at the destination: only overload is answered.
pub fn waiter_failure(fault: Fault) -> Option<Response> {
    (fault == Fault::Overloaded).then_some(Response::Overloaded)
}

/// Evidence about one link, independent of process readiness.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkOutcome {
    Success,
    Timeout,
    Refused,
    ProtocolFailure,
}

/// Link evidence from one operation. Misses and credential rejections do not
/// open transport circuits.
pub fn operation_link_outcome(result: Result<(), Fault>) -> Option<LinkOutcome> {
    match result {
        Err(Fault::Io | Fault::Os | Fault::Unavailable) => Some(LinkOutcome::Refused),
        Err(Fault::DeadlineExceeded) => Some(LinkOutcome::Timeout),
        Err(Fault::BadGateway | Fault::CorruptRecord) => Some(LinkOutcome::ProtocolFailure),
        Err(Fault::Canceled | Fault::Overloaded) => None,
        _ => Some(LinkOutcome::Success),
    }
}

/// Result of one outbound exchange, as the requester sees it after verifying the reverse chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exchange {
    /// A materialized response. `overloaded` is true for a signed overload.
    Complete { overloaded: bool },
    /// The exchange failed. `socket_failure` is true when the immediate socket failed.
    Failed { fault: Fault, socket_failure: bool },
}

/// Link, adaptive admission, and silence evidence from one exchange. Only a
/// socket failure blames the immediate peer; a downstream error never does.
pub fn exchange_evidence(
    exchange: Exchange,
    admitted: bool,
) -> (
    Option<LinkOutcome>,
    crate::flow::AdaptiveOutcome,
    Option<bool>,
) {
    use crate::flow::AdaptiveOutcome as Outcome;
    match exchange {
        Exchange::Complete { overloaded: true } => {
            (Some(LinkOutcome::Success), Outcome::Neutral, Some(true))
        }
        Exchange::Complete { overloaded: false } => {
            (Some(LinkOutcome::Success), Outcome::Verified, Some(true))
        }
        Exchange::Failed {
            fault,
            socket_failure,
        } => (
            (socket_failure && !admitted).then_some(LinkOutcome::Refused),
            // A local Overloaded is a refused worker quota (ciphertext,
            // request context, receive window). Those quotas already reject
            // fast and recover by reclaim, and they are per worker, so halving
            // the node-wide peer limit would throttle every worker for one
            // worker's budget and take minutes to recover.
            Outcome::Neutral,
            (!socket_failure && matches!(fault, Fault::DeadlineExceeded | Fault::Canceled))
                .then_some(false),
        ),
    }
}

/// Authenticated outcome of a peer response.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Page,
    Metadata,
    Selected,
    NotFound,
    /// Per-page results of a `prefetch` operation.
    Prefetch,
    /// Failure outcomes any hop may report (`unavailable`, `overloaded`, ...).
    Other,
}

impl Outcome {
    pub fn from_wire(value: &str) -> Self {
        match value {
            "page" => Self::Page,
            "metadata" => Self::Metadata,
            "selected" => Self::Selected,
            "not-found" => Self::NotFound,
            "prefetch" => Self::Prefetch,
            _ => Self::Other,
        }
    }

    /// Outcomes that assert successful data or authoritative absence; only the
    /// requested destination may sign these, a relay only its own failure.
    pub fn asserts_success(self) -> bool {
        !matches!(self, Self::Other)
    }

    /// Whether this outcome answers only a `prefetch` operation.
    pub fn is_prefetch(self) -> bool {
        matches!(self, Self::Prefetch)
    }

    /// Outcomes that must echo the requested operation name.
    pub fn echoes_operation(self) -> bool {
        matches!(self, Self::Page | Self::Metadata)
    }
}

/// `not-found` answers only a fresh acquire for metadata.
pub fn not_found_ok(operation: &str, mode: &str, selector: &str) -> bool {
    operation == "metadata" && mode == "acquire" && selector == "fresh"
}

/// A grant is issued for the route's membership.
pub fn grant_membership_ok(grant: u64, route: u64) -> bool {
    grant == route
}

/// A grant names the requester of the exchange as its receiver.
pub fn grant_receiver_ok<N: PartialEq>(requester: &N, receiver: &N) -> bool {
    requester == receiver
}

/// A grant never outlives the signed route and is not already expired.
pub fn grant_deadline_ok(grant_ms: u64, route_ms: u64, now_ms: u64) -> bool {
    grant_ms <= route_ms && grant_ms > now_ms
}

/// A selected page spends exactly one page of the requested page budget.
pub fn page_budget_ok(granted: u64, requested: u64) -> bool {
    granted.checked_add(1) == Some(requested)
}

/// A selected page spends exactly its ciphertext length of the byte budget.
pub fn byte_budget_ok(granted: u64, ciphertext: u64, requested: u64) -> bool {
    granted.checked_add(ciphertext) == Some(requested)
}

/// A granted flight count answers exactly a request that asked for one, and
/// never exceeds what was asked.
pub fn flights_ok(granted: Option<u16>, requested: Option<u16>) -> bool {
    granted.is_some() == requested.is_some() && granted <= requested
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn link_backoff_doubles_caps_and_bounds_jitter() {
        use std::time::Duration;
        assert_eq!(link_backoff(0, 0), Duration::from_millis(100));
        assert_eq!(link_backoff(1, 0), Duration::from_millis(100));
        assert_eq!(link_backoff(2, 0), Duration::from_millis(200));
        assert_eq!(link_backoff(40, 0), Duration::from_millis(20_000));
        assert_eq!(link_backoff(1, 25), Duration::from_millis(125));
        assert_eq!(link_backoff(1, 26), Duration::from_millis(100));
        assert!(link_backoff(40, u64::MAX) <= Duration::from_millis(25_000));
    }

    #[test]
    fn deadline_and_direct_hops() {
        #[allow(clippy::disallowed_methods)]
        let now = Instant::now();
        let later = now + std::time::Duration::from_secs(1);
        assert_eq!(validate(later, now), Ok(()));
        assert_eq!(validate(now, now), Err(RouteFault::DeadlineExceeded));
        assert_eq!(decide_hop(&1, &1, true), Hop::Serve);
        assert_eq!(decide_hop(&1, &2, true), Hop::Misdirected);
        assert_eq!(decide_hop(&1, &1, false), Hop::StaleMembership);
    }

    #[test]
    fn failure_tables_match_production() {
        use Fault::*;
        let all = [
            Overloaded,
            Unavailable,
            Io,
            Os,
            DeadlineExceeded,
            BadGateway,
            CorruptRecord,
            Canceled,
            HopBudgetExhausted,
            IncompatibleMembership,
            NotFound,
            VersionUnavailable,
            Unauthorized,
            OriginForbidden,
            MissingKey,
            Other,
        ];
        for fault in all {
            let expected = if fault == Overloaded {
                UnverifiedFailure::Overloaded
            } else {
                UnverifiedFailure::Close
            };
            assert_eq!(unverified_failure(fault), expected, "{fault:?}");
        }
        for fault in all {
            assert_eq!(
                waiter_failure(fault).is_some(),
                fault == Overloaded,
                "{fault:?}"
            );
            let link = operation_link_outcome(Err(fault));
            assert_eq!(
                link.is_none(),
                matches!(fault, Canceled | Overloaded),
                "{fault:?}"
            );
        }
        assert_eq!(serve_failure(Unauthorized), Some(Response::OriginRejected));
        assert_eq!(serve_failure(MissingKey), Some(Response::Unavailable));
        assert_eq!(serve_failure(DeadlineExceeded), None);
        assert_eq!(serve_failure(HopBudgetExhausted), None);
        assert_eq!(operation_link_outcome(Ok(())), Some(LinkOutcome::Success));
        assert_eq!(
            operation_link_outcome(Err(NotFound)),
            Some(LinkOutcome::Success)
        );
        assert_eq!(
            operation_link_outcome(Err(DeadlineExceeded)),
            Some(LinkOutcome::Timeout)
        );
    }

    #[test]
    fn exchange_evidence_never_blames_downstream() {
        use crate::flow::AdaptiveOutcome as A;
        let failed = |fault, socket_failure| Exchange::Failed {
            fault,
            socket_failure,
        };
        assert_eq!(
            exchange_evidence(Exchange::Complete { overloaded: true }, true).0,
            Some(LinkOutcome::Success)
        );
        assert_eq!(
            exchange_evidence(failed(Fault::Io, true), false).0,
            Some(LinkOutcome::Refused)
        );
        assert_eq!(exchange_evidence(failed(Fault::Io, true), true).0, None);
        assert_eq!(exchange_evidence(failed(Fault::Io, false), false).0, None);
        assert!(matches!(
            exchange_evidence(Exchange::Complete { overloaded: true }, false).1,
            A::Neutral
        ));
        assert!(matches!(
            exchange_evidence(Exchange::Complete { overloaded: false }, false).1,
            A::Verified
        ));
        // Local quota refusals do not shrink node-wide peer admission.
        assert!(matches!(
            exchange_evidence(failed(Fault::Overloaded, false), false).1,
            A::Neutral
        ));
    }

    #[test]
    fn silence_evidence_counts_answers_and_unanswered_exchanges_only() {
        let failed = |fault, socket_failure| Exchange::Failed {
            fault,
            socket_failure,
        };
        use Fault::*;
        // A failed socket is link health's evidence, not silence.
        for (exchange, silence) in [
            (Exchange::Complete { overloaded: true }, Some(true)),
            (failed(DeadlineExceeded, false), Some(false)),
            (failed(Canceled, false), Some(false)),
            (failed(DeadlineExceeded, true), None),
            (failed(Canceled, true), None),
            (failed(Unavailable, false), None),
            (failed(Io, false), None),
            (failed(Overloaded, false), None),
        ] {
            assert_eq!(
                exchange_evidence(exchange, false).2,
                silence,
                "{exchange:?}"
            );
        }
    }

    #[test]
    fn outcomes_and_authority() {
        for (wire, success) in [
            ("page", true),
            ("metadata", true),
            ("selected", true),
            ("not-found", true),
            ("prefetch", true),
            ("held", false),
            ("warmed", false),
            ("released", false),
            ("unavailable", false),
            ("overloaded", false),
            ("stale-membership", false),
        ] {
            let outcome = Outcome::from_wire(wire);
            assert_eq!(outcome.asserts_success(), success, "{wire}");
        }
        assert!(Outcome::Prefetch.is_prefetch());
        assert!(!Outcome::Page.is_prefetch());
        assert!(!Outcome::Selected.echoes_operation());
        assert!(not_found_ok("metadata", "acquire", "fresh"));
        assert!(!not_found_ok("page", "acquire", "fresh"));
        assert!(!not_found_ok("metadata", "copy-only", "fresh"));
        assert!(!not_found_ok("metadata", "acquire", "pinned"));
    }

    #[test]
    fn grant_arithmetic() {
        // A grant valid against membership 7, receiver 1, deadline 1000, page
        // budget 4, byte budget 100, and 3 flights, then each field broken.
        assert!(grant_membership_ok(7, 7) && !grant_membership_ok(8, 7));
        assert!(grant_receiver_ok(&1, &1) && !grant_receiver_ok(&1, &2));
        assert!(grant_deadline_ok(1000, 1000, 999));
        assert!(!grant_deadline_ok(1000, 1000, 1000), "expired grant");
        assert!(!grant_deadline_ok(1001, 1000, 0));
        assert!(page_budget_ok(3, 4) && !page_budget_ok(4, 4));
        assert!(byte_budget_ok(60, 40, 100) && !byte_budget_ok(61, 40, 100));
        assert!(flights_ok(Some(2), Some(3)));
        assert!(!flights_ok(Some(4), Some(3)) && !flights_ok(None, Some(3)));
        assert!(!page_budget_ok(u64::MAX, 0));
        assert!(!byte_budget_ok(u64::MAX, 1, 0));
        assert!(flights_ok(None, None));
        assert!(!flights_ok(Some(1), None));
    }
}
