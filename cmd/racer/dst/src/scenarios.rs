//! Built-in scenarios run by `make racer-dst` and the CI seed set.
use crate::{
    Scenario,
    authority::{self, ApiFaults},
    engine::{MILLIS, SECONDS},
    fixture::lane_pair,
    invariants::{Class, all_roles_settled},
    scenario::FaultMix,
    world::Fault,
};

/// Three authorities and the fake API elect one primary and keep it, with
/// no faults.
pub fn authority_election() -> Scenario {
    authority::scenario(
        "authority-election",
        3,
        FaultMix::default(),
        ApiFaults::default(),
        180 * SECONDS,
    )
}

/// Partitions between authorities and the API server or each other.
pub fn authority_partitions() -> Scenario {
    authority::scenario(
        "authority-partitions",
        3,
        FaultMix {
            max_faults: 4,
            partition: 1,
            max_downtime: 90 * SECONDS,
            ..FaultMix::default()
        },
        ApiFaults::default(),
        420 * SECONDS,
    )
}

/// Authorities crash and restart with the same Pod identity.
pub fn authority_crash_restart() -> Scenario {
    authority::scenario(
        "authority-crash-restart",
        3,
        FaultMix {
            max_faults: 4,
            crash_restart: 1,
            max_downtime: 60 * SECONDS,
            ..FaultMix::default()
        },
        ApiFaults::default(),
        420 * SECONDS,
    )
}

/// Authority clocks run up to 10% fast or slow, with partitions.
pub fn authority_clock_skew() -> Scenario {
    authority::scenario(
        "authority-clock-skew",
        3,
        FaultMix {
            max_faults: 5,
            clock_rate: 2,
            partition: 1,
            max_downtime: 90 * SECONDS,
            max_rate_ppm: 100_000,
            ..FaultMix::default()
        },
        ApiFaults::default(),
        420 * SECONDS,
    )
}

/// Spurious write conflicts and dropped watches from the API server, with
/// crashes.
pub fn authority_api_faults() -> Scenario {
    authority::scenario(
        "authority-api-faults",
        3,
        FaultMix {
            max_faults: 2,
            crash_restart: 1,
            max_downtime: 30 * SECONDS,
            ..FaultMix::default()
        },
        ApiFaults {
            conflict_ppm: 2_000,
            watch_drop_ppm: 500,
        },
        300 * SECONDS,
    )
}

/// Every built-in scenario.
pub fn catalog() -> Vec<Scenario> {
    vec![
        authority_election(),
        authority_partitions(),
        authority_crash_restart(),
        authority_clock_skew(),
        authority_api_faults(),
        Scenario::new("lane-pair")
            .roles(|env| lane_pair(env, 8))
            .with(all_roles_settled())
            .expect_quiescent()
            .end(10 * SECONDS),
        Scenario::new("lane-pair-faults")
            .nodes(3)
            .roles(|env| lane_pair(env, 6))
            // Drawn crashes start before 9 s, so the last restart still leaves
            // a second to finish: six rounds of a 1-6 ms sleep plus at worst
            // 15x disk operations and a 20% slow clock need well under 100 ms
            // (`fixture::lane_pair`). With faults up to 10 s a crash at 9.99 s
            // leaves the restarted writer mid-round at the end, which
            // `expect_quiescent` reports as unfinished work.
            .fault_window(9 * SECONDS)
            .fault(
                3 * MILLIS,
                Fault::ClockSkew {
                    node: 2,
                    offset_ns: -250 * MILLIS as i64,
                },
            )
            .fault(7 * MILLIS, Fault::Crash { node: 1 })
            .fault(12 * MILLIS, Fault::Restart { node: 1 })
            .fault_mix(FaultMix {
                max_faults: 4,
                crash_restart: 3,
                partition: 1,
                slow_peer: 1,
                clock_skew: 1,
                max_downtime: 20 * MILLIS,
                max_skew_ns: SECONDS,
                clock_rate: 1,
                max_rate_ppm: 200_000,
                first_node: 0,
            })
            .with(all_roles_settled())
            .expect_quiescent()
            .invariant("bounded-steps-per-node", Class::Safety, |probe| {
                // Every node runs at most two roles.
                let mut per = [0u32; 3];
                for r in probe.roles {
                    per[r.node as usize] += 1;
                }
                if per.iter().all(|n| *n <= 2) {
                    Ok(())
                } else {
                    Err(format!("roles per node {per:?}"))
                }
            })
            .end(10 * SECONDS),
    ]
}

/// The scenario named `name`.
pub fn find(name: &str) -> Option<Scenario> {
    catalog()
        .into_iter()
        .chain(crate::app::catalog())
        .find(|s| s.name == name)
}
