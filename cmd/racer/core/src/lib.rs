//! Sans-IO Racer decision logic.
//!
//! The production dataplane and `racer-dst` both call this crate. Callers pass time and an explicit
//! RNG ([`rng::SplitMix64`]) in; the crate never reads clocks, spawns threads, or reads OS
//! randomness (Clippy's disallowed methods and the purity graph check enforce this).

pub mod admission;
pub mod backoff;
pub mod cache;
pub mod flow;
pub mod liveness;
pub mod peer_health;
pub mod prefetch;
pub mod read;
pub mod rng;
pub mod route;
