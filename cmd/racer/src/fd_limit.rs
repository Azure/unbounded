//! Startup check that the process may open every descriptor its budgets admit.
//!
//! Connection budgets are admission limits, not descriptor reservations:
//! a node that admits more sockets than `RLIMIT_NOFILE` allows fails with
//! `EMFILE` under load instead of answering `Overloaded`. Startup therefore
//! computes the descriptor budget from the node-wide limits and raises the soft
//! limit toward the hard limit when needed. Before that, [`fit`] lowers the
//! connection ceilings the environment left unset until the budget fits the
//! hard limit; startup is refused only when even their floors do not fit.

use crate::config::{Limits, ScaledLimits};
use crate::error::{Error, Result};
use crate::sizing::Floors;
use std::num::NonZeroUsize;

/// Descriptors outside the per-worker budgets: listeners, the store and its
/// files, control, diagnostics, helper threads, and the standard streams.
pub const BASE_DESCRIPTORS: u64 = 1024;

/// Per-worker descriptors outside the connection budgets: the
/// io_uring instance, wakeup eventfds, per-worker listeners, and cache files.
pub const WORKER_DESCRIPTORS: u64 = 64;

/// Variables whose values set the descriptor budget, named in errors.
pub const VARIABLES: &str = "RACER_CLIENT_CONNECTIONS(_PER_WORKER), RACER_PEER_CONNECTIONS(_PER_WORKER), RACER_OUTBOUND_CONNECTIONS(_PER_WORKER), RACER_IO_WORKERS";

/// Descriptors needed for node-wide (not partitioned) `limits` across `workers` I/O workers.
/// Saturates instead of overflowing.
pub fn required(limits: &Limits, workers: usize) -> u64 {
    let count = |n: std::num::NonZeroUsize| n.get() as u64;
    BASE_DESCRIPTORS
        .saturating_add(count(limits.client_connections))
        .saturating_add(count(limits.peer_connections))
        .saturating_add(count(limits.outbound_connections))
        .saturating_add((workers as u64).saturating_mul(WORKER_DESCRIPTORS))
}

/// The soft limit to set, `None` when the current soft limit already suffices,
/// or the operator-facing error when the hard limit is below `required`.
pub fn plan(required: u64, soft: u64, hard: u64) -> std::result::Result<Option<u64>, String> {
    if soft >= required {
        Ok(None)
    } else if hard >= required {
        Ok(Some(required))
    } else {
        Err(message(required, hard))
    }
}

/// Explain an insufficient hard `RLIMIT_NOFILE` and how to fix it.
pub fn message(required: u64, hard: u64) -> String {
    format!(
        "RLIMIT_NOFILE hard limit {hard} is below the {required} file descriptors required by the configured budgets; raise the hard limit (for example the container runtime's nofile ulimit) or lower {VARIABLES}"
    )
}

/// Lower the unset connection ceilings in node-wide `limits` until the
/// descriptors for `workers` workers fit `hard`: peer connections first, then
/// client, then outbound, each no lower than its floor. Returns the required
/// count before and after when anything was lowered.
///
/// # Errors
/// The operator-facing message when the requirement at the floors still exceeds `hard`.
pub fn fit(
    limits: &mut Limits,
    unset: &ScaledLimits,
    workers: usize,
    hard: u64,
    floors: &Floors,
) -> std::result::Result<Option<(u64, u64)>, String> {
    let before = required(limits, workers);
    let mut excess = before.saturating_sub(hard);
    if excess == 0 {
        return Ok(None);
    }
    for (lower, value, floor) in [
        (
            unset.peer_connections,
            &mut limits.peer_connections,
            floors.peer_connections,
        ),
        (
            unset.client_connections,
            &mut limits.client_connections,
            floors.client_connections,
        ),
        (
            unset.outbound_connections,
            &mut limits.outbound_connections,
            floors.outbound_connections,
        ),
    ] {
        let current = value.get() as u64;
        let cut = current.saturating_sub(floor.max(1)).min(excess);
        if lower && cut > 0 {
            *value = NonZeroUsize::new(usize::try_from(current - cut).unwrap_or(usize::MAX))
                .unwrap_or(NonZeroUsize::MIN);
            excess -= cut;
        }
    }
    let after = required(limits, workers);
    if after > hard {
        return Err(message(after, hard));
    }
    Ok(Some((before, after)))
}

/// The hard `RLIMIT_NOFILE`.
///
/// # Errors
/// [`Error::Unavailable`] after logging when the limit cannot be read.
pub fn hard_limit() -> Result<u64> {
    let mut current = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `current` is a valid, writable rlimit for the call's duration.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut current) } != 0 {
        eprintln!(
            "racer: stage=fd-limit error={}",
            std::io::Error::last_os_error()
        );
        return Err(Error::Unavailable);
    }
    Ok(current.rlim_max)
}

/// Ensure the soft `RLIMIT_NOFILE` covers `limits` across `workers` workers.
///
/// # Errors
/// Returns [`Error::InvalidConfiguration`] after logging when the hard limit is
/// too low, or [`Error::Unavailable`] when the limit cannot be read or set.
pub fn ensure(limits: &Limits, workers: usize) -> Result<()> {
    let required = required(limits, workers);
    let mut current = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `current` is a valid, writable rlimit for the call's duration.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut current) } != 0 {
        eprintln!(
            "racer: stage=fd-limit error={}",
            std::io::Error::last_os_error()
        );
        return Err(Error::Unavailable);
    }
    match plan(required, current.rlim_cur, current.rlim_max) {
        Ok(None) => Ok(()),
        Ok(Some(soft)) => {
            let raised = libc::rlimit {
                rlim_cur: soft,
                rlim_max: current.rlim_max,
            };
            // SAFETY: `raised` is a valid rlimit; lowering nothing below the hard limit.
            if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raised) } != 0 {
                eprintln!(
                    "racer: stage=fd-limit error={}",
                    std::io::Error::last_os_error()
                );
                return Err(Error::Unavailable);
            }
            eprintln!(
                "racer: stage=fd-limit raised soft RLIMIT_NOFILE from {} to {soft}",
                current.rlim_cur
            );
            Ok(())
        }
        Err(message) => {
            eprintln!("racer: stage=fd-limit error={message}");
            Err(Error::InvalidConfiguration)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroUsize;

    fn limits(client: usize, peer: usize, outbound: usize) -> Limits {
        let n = |v| NonZeroUsize::new(v).unwrap();
        Limits {
            client_connections: n(client),
            peer_connections: n(peer),
            outbound_connections: n(outbound),
            ..Limits::default()
        }
    }

    #[test]
    fn sixteen_default_workers_need_about_thirty_seven_thousand() {
        let workers = 16;
        let l = limits(64 * workers, 2048 * workers, 64 * workers);
        assert_eq!(required(&l, workers), 1024 + 1024 + 32_768 + 1024 + 1024);
    }

    #[test]
    fn connections_count_once_and_workers_add_overhead() {
        let base = required(&limits(1, 1, 1), 0);
        assert_eq!(base, BASE_DESCRIPTORS + 3);
        assert_eq!(required(&limits(1, 1, 2), 0), base + 1);
        assert_eq!(required(&limits(1, 1, 1), 3), base + 3 * WORKER_DESCRIPTORS);
    }

    #[test]
    fn required_saturates() {
        assert_eq!(required(&limits(1, 1, 1), usize::MAX), u64::MAX);
    }

    #[test]
    fn plan_keeps_a_sufficient_soft_limit() {
        assert_eq!(plan(100, 100, 100), Ok(None));
        assert_eq!(plan(100, 200, 50), Ok(None));
    }

    #[test]
    fn plan_raises_soft_limit_to_required() {
        assert_eq!(plan(100, 10, 100), Ok(Some(100)));
        assert_eq!(plan(100, 10, u64::MAX), Ok(Some(100)));
    }

    #[test]
    fn plan_rejects_low_hard_limit_naming_the_budgets() {
        let error = plan(40_000, 1024, 4096).unwrap_err();
        assert_eq!(error, message(40_000, 4096));
        assert!(error.contains("hard limit 4096"), "{error}");
        assert!(error.contains("40000 file descriptors"), "{error}");
        for name in [
            "RACER_CLIENT_CONNECTIONS",
            "RACER_PEER_CONNECTIONS",
            "RACER_OUTBOUND_CONNECTIONS",
            "RACER_IO_WORKERS",
        ] {
            assert!(error.contains(name), "{name} missing from {error}");
        }
    }

    fn unset() -> ScaledLimits {
        ScaledLimits {
            client_connections: true,
            peer_connections: true,
            outbound_connections: true,
            ..ScaledLimits::default()
        }
    }

    fn floors() -> Floors {
        Floors {
            client_connections: 12,
            peer_connections: 1,
            outbound_connections: 8,
            ..Floors::default()
        }
    }

    #[test]
    fn fit_keeps_limits_that_already_fit() {
        let mut l = limits(64, 2048, 64);
        let before = l.clone();
        let need = required(&l, 1);
        assert_eq!(fit(&mut l, &unset(), 1, need, &floors()), Ok(None));
        assert_eq!(l, before);
    }

    #[test]
    fn fit_lowers_peer_then_client_then_outbound_to_their_floors() {
        let mut l = limits(64, 2048, 64);
        let need = required(&l, 1);
        // Peer connections alone cover a small shortfall.
        assert_eq!(
            fit(&mut l, &unset(), 1, need - 100, &floors()),
            Ok(Some((need, need - 100)))
        );
        assert_eq!(
            (l.client_connections.get(), l.peer_connections.get()),
            (64, 1948)
        );
        // Past the peer floor, client and then outbound connections give way.
        let mut l = limits(64, 2048, 64);
        let at_peer_floor = need - 2047;
        assert_eq!(
            fit(&mut l, &unset(), 1, at_peer_floor - 60, &floors()),
            Ok(Some((need, at_peer_floor - 60)))
        );
        assert_eq!(
            (
                l.client_connections.get(),
                l.peer_connections.get(),
                l.outbound_connections.get()
            ),
            (12, 1, 56)
        );
    }

    #[test]
    fn fit_fails_when_floors_or_explicit_values_do_not_fit() {
        let mut l = limits(64, 2048, 64);
        let floor_need = BASE_DESCRIPTORS + 12 + 1 + 8 + WORKER_DESCRIPTORS;
        assert_eq!(
            fit(&mut l, &unset(), 1, floor_need, &floors()).map(|f| f.map(|(_, after)| after)),
            Ok(Some(floor_need))
        );
        let mut l = limits(64, 2048, 64);
        assert_eq!(
            fit(&mut l, &unset(), 1, floor_need - 1, &floors()),
            Err(message(floor_need, floor_need - 1))
        );
        // Explicit connection budgets are never lowered.
        let mut l = limits(64, 2048, 64);
        let need = required(&l, 1);
        assert_eq!(
            fit(&mut l, &ScaledLimits::default(), 1, need - 1, &floors()),
            Err(message(need, need - 1))
        );
        assert_eq!(l.peer_connections.get(), 2048);
    }

    #[test]
    fn hard_limit_is_readable() {
        assert!(hard_limit().unwrap() > 0);
    }

    #[test]
    fn ensure_accepts_a_tiny_budget() {
        ensure(&limits(1, 1, 1), 1).unwrap();
    }
}
