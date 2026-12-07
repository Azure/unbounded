//! `racer-dst`: the deterministic simulation test harness for Racer.
//!
//! One harness, one choice stream, one engine, one invariant set and one cost
//! model for the whole Racer application. Production code runs on simulated
//! I/O; a few paths (client listeners, crash cuts) still have simulation
//! variants behind the `dst` feature. A run is a pure function of
//! `(scenario, choice stream)`: world scenarios draw every decision from
//! [`Choices`], and app scenarios take one seed from it.
//!
//! # Layout
//!
//! | Module | Role |
//! |---|---|
//! | [`app`] | Full fidelity Racer application worlds (`racer::app::dst`) |
//! | [`authority`] | Full fidelity control plane: real `racer-authority` authorities and the fake API |
//! | [`choices`] | The choice stream: seeded PRNG (CI), record/replay, shrinking, seed files |
//! | [`engine`] | Virtual time ([`engine::Nanos`]), event queue with deterministic ties, [`engine::TraceHash`] |
//! | [`costs`] | The checked-in `costs.toml` cost table and its parser |
//! | [`world`] | Nodes, roles ([`world::SimRole`], [`world::LaneRole`]), the one-thread scheduler, faults |
//! | [`invariants`] | Safety/resource/liveness registration and built-ins |
//! | [`scenario`] | Builder API: nodes, roles, faults, invariants and bounds |
//! | [`determinism`] | Double-run trace comparison and failure shrinking |
//! | [`fixture`] | A minimal racer-io node (two lanes, sim disk, timers, mailbox) |
//! | [`scenarios`] | Built-in scenario catalog run by `make racer-dst` |
//! | [`seeds`] | The seed sets `make racer-dst` runs |
//!
//! # Running
//!
//! `make racer-dst` runs `dst/seeds/ci.txt` and `dst/seeds/regressions.txt`
//! (each entry twice, comparing trace hashes). Environment: `DST_SEEDS` (a
//! seed file path, or a count `N` to run seeds `1..=N` of every non-app
//! scenario, then `regressions.txt`), `DST_STEPS` (step budget per
//! run), `DST_FILTER` (scenario name substring). A failure prints a shrunk
//! `words=` entry; check it into `dst/seeds/regressions.txt`.
//!
//! # Plugging in the real application (Full fidelity)
//!
//! A scenario's node factory ([`Scenario::roles`]) receives a
//! [`world::NodeEnv`] and returns the node's roles. For Full fidelity the
//! factory assembles the real `racer` application through the same
//! `Application` path as `main`, with:
//!
//! - every reactor built by [`world::NodeEnv::reactor`] (or on
//!   `Driver::Sim(env.os.clone())` with [`world::NodeEnv::worker_ctx`]), so
//!   disk, sockets and timers are simulated and time and entropy come from the
//!   world;
//! - every thread of the production process returned as one role: I/O lanes
//!   wrap `racer_io::exec::Lane` in [`world::LaneRole`]; other roles
//!   (crypto helpers, RDMA owner, GPU executors, authority shell) implement
//!   [`world::SimRole`] over their racer-io parts;
//! - per-node context for former process globals, so crash/restart
//!   ([`world::Fault::Crash`], [`world::Fault::Restart`]) rebuilds a node
//!   through the real startup path on the surviving simulated disk.
//!
//! Application observations become invariants: roles report violations via
//! [`world::Reporter`] and fold observed data into the [`world::Trace`].
//! Invariant checks see an [`invariants::Probe`] with world time, step count
//! and per-role scheduler state.
//!
//! # Determinism rules
//!
//! No `std::collections::{HashMap, HashSet}` in this crate (enforced by
//! `tests/no_random_state.rs`); use `BTreeMap` or a fixed-seed hasher. No host
//! clock or OS entropy on behavior paths: use the node's `WorkerCtx`.
#![deny(missing_docs)]
#![recursion_limit = "512"]

pub mod app;
pub mod authority;
pub mod choices;
pub mod costs;
pub mod determinism;
pub mod engine;
pub mod fixture;
pub mod invariants;
pub mod scenario;
pub mod scenarios;
pub mod seeds;
pub mod world;

pub use choices::Choices;
pub use scenario::Scenario;
pub use world::World;
