//! `racer-dst` runner: every seed entry runs twice and must match.
//!
//! Environment: `DST_SEEDS` (a seed file path, or a count `N` to run seeds
//! `1..=N` of every non-app scenario, then `seeds/regressions.txt`; default
//! `seeds/ci.txt` then `seeds/regressions.txt`), `DST_STEPS` (step budget per
//! run) and `DST_FILTER` (scenario name substring).
use std::process::ExitCode;

use racer_dst::{
    choices::{SeedEntry, Source},
    determinism::{run_twice, shrink_failure},
    scenarios, seeds,
};

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// The entries to run.
fn entries() -> Result<Vec<SeedEntry>, String> {
    match var("DST_SEEDS") {
        Some(spec) => match spec.trim().parse::<u64>() {
            Ok(count) => seeds::counted(count),
            Err(_) => seeds::read(spec.trim()),
        },
        None => seeds::default_set(),
    }
}

fn main() -> ExitCode {
    if std::env::args_os().len() > 1 {
        eprintln!(
            "racer-dst: no arguments; seed runs are configured by DST_SEEDS, DST_STEPS and \
             DST_FILTER"
        );
        return ExitCode::from(2);
    }
    let entries = match entries() {
        Ok(entries) => entries,
        Err(e) => {
            eprintln!("racer-dst: {e}");
            return ExitCode::FAILURE;
        }
    };
    let steps = match var("DST_STEPS").map(|s| s.trim().parse::<u64>()) {
        None => None,
        Some(Ok(steps)) => Some(steps),
        Some(Err(_)) => {
            eprintln!("racer-dst: DST_STEPS must be an unsigned integer");
            return ExitCode::FAILURE;
        }
    };
    let filter = var("DST_FILTER").unwrap_or_default();
    let (mut ran, mut failed) = (0u32, 0u32);
    for entry in entries {
        if !entry.scenario.contains(&filter) {
            continue;
        }
        let Some(mut scenario) = scenarios::find(&entry.scenario) else {
            eprintln!("racer-dst: unknown scenario in {entry}");
            failed += 1;
            continue;
        };
        if let Some(steps) = steps {
            scenario = scenario.max_steps(steps).allow_truncation();
        }
        ran += 1;
        match run_twice(&scenario, &entry.source) {
            Err(divergence) => {
                failed += 1;
                eprintln!("FAIL {entry}: {divergence}");
            }
            Ok(outcome) => match &outcome.failure {
                None => println!(
                    "ok   {entry}: trace {:016x} steps {} end {} ns",
                    outcome.trace, outcome.steps, outcome.end
                ),
                Some(failure) => {
                    failed += 1;
                    eprintln!("FAIL {entry}: {failure}");
                    if let Some(words) = shrink_failure(&scenario, &entry.source, 2000) {
                        let shrunk = SeedEntry {
                            scenario: entry.scenario.clone(),
                            source: Source::Words(words),
                        };
                        eprintln!("     shrunk: {shrunk}");
                    }
                }
            },
        }
    }
    println!("racer-dst: {ran} entries, {failed} failed");
    if failed == 0 && ran > 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
