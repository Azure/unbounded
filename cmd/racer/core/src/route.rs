//! Route rules shared by the dataplane and `peer-wire`: every exchange is a
//! direct link from its origin to its destination.

use std::time::Instant;

/// Why a route is rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteFault {
    /// The authenticated deadline has passed.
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
    /// The authenticated membership is not one this node can resolve.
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
    /// `Overloaded`: the destination or local admission refused the exchange.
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

/// Peer evidence from one operation. Misses and credential rejections do not
/// open circuits; cancellation and local overload say nothing about the peer.
pub fn operation_link_outcome(result: Result<(), Fault>) -> Option<crate::peer_health::Outcome> {
    use crate::peer_health::Outcome as O;
    match result {
        Err(
            Fault::Io
            | Fault::Os
            | Fault::Unavailable
            | Fault::DeadlineExceeded
            | Fault::BadGateway
            | Fault::CorruptRecord,
        ) => Some(O::PeerFailure),
        Err(Fault::Canceled | Fault::Overloaded) => None,
        _ => Some(O::Verified),
    }
}

/// Result of one outbound exchange, as the requester sees it after verifying the reverse chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exchange {
    /// A materialized response. `overloaded` is true for a authenticated overload.
    Complete { overloaded: bool },
    /// The exchange failed. `socket_failure` is true when the immediate socket failed.
    Failed { fault: Fault, socket_failure: bool },
}

/// Peer health and silence evidence from one exchange. Only a socket failure
/// blames the immediate peer; a downstream error never does.
pub fn exchange_evidence(exchange: Exchange) -> (crate::peer_health::Outcome, Option<bool>) {
    use crate::peer_health::Outcome as O;
    match exchange {
        Exchange::Complete { overloaded: true } => (O::Answered, Some(true)),
        Exchange::Complete { overloaded: false } => (O::Verified, Some(true)),
        Exchange::Failed {
            fault,
            socket_failure,
        } => (
            // A local Overloaded is a refused worker quota (ciphertext,
            // request context, receive window). Those quotas already reject
            // fast and recover by reclaim, so they never halve a peer limit.
            if socket_failure {
                O::PeerFailure
            } else {
                O::Neutral
            },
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

#[cfg(test)]
mod tests {
    use super::*;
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
        use crate::peer_health::Outcome as O;
        assert_eq!(operation_link_outcome(Ok(())), Some(O::Verified));
        assert_eq!(operation_link_outcome(Err(NotFound)), Some(O::Verified));
        assert_eq!(
            operation_link_outcome(Err(DeadlineExceeded)),
            Some(O::PeerFailure)
        );
    }

    #[test]
    fn exchange_evidence_never_blames_downstream() {
        use crate::peer_health::Outcome as O;
        let failed = |fault, socket_failure| Exchange::Failed {
            fault,
            socket_failure,
        };
        for (exchange, outcome) in [
            (Exchange::Complete { overloaded: true }, O::Answered),
            (Exchange::Complete { overloaded: false }, O::Verified),
            (failed(Fault::Io, true), O::PeerFailure),
            (failed(Fault::Io, false), O::Neutral),
            (failed(Fault::DeadlineExceeded, false), O::Neutral),
            // Local quota refusals do not shrink peer admission.
            (failed(Fault::Overloaded, false), O::Neutral),
        ] {
            assert_eq!(exchange_evidence(exchange).0, outcome, "{exchange:?}");
        }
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
            assert_eq!(exchange_evidence(exchange).1, silence, "{exchange:?}");
        }
    }

    #[test]
    fn outcomes_and_authority() {
        for (wire, success) in [
            ("page", true),
            ("metadata", true),
            ("selected", false),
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
        assert!(not_found_ok("metadata", "acquire", "fresh"));
        assert!(!not_found_ok("page", "acquire", "fresh"));
        assert!(!not_found_ok("metadata", "copy-only", "fresh"));
        assert!(!not_found_ok("metadata", "acquire", "pinned"));
    }
}
