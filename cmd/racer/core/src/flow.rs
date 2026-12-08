//! Pure flow-control mechanisms shared with `flow-control`: resource classes, endpoint circuits,
//! and the evidence adaptive admission consumes. `flow-control` re-exports them and adds the
//! IO-bound parts (quotas, charged buffers, adaptive admission, and handoffs).
//!
//! Callers pass time in; nothing here reads clocks, spawns threads, or reads OS randomness.

mod circuit;

pub use circuit::{Circuits, Probe};
use std::time::{Duration, Instant};

/// Admission failures, independent of application error policy.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// The requested geometry or state transition is invalid.
    InvalidInput,

    /// A resource or keyed fairness limit is exhausted.
    Overloaded,

    /// Admission has stopped or its shared state is unavailable.
    Unavailable,

    /// An I/O operation failed.
    Io,
}

impl std::fmt::Display for Error {
    /// Describe the failure without application resource names.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidInput => "invalid flow-control input",
            Self::Overloaded => "flow-control quota exhausted",
            Self::Unavailable => "flow control unavailable",
            Self::Io => "flow-control I/O failed",
        })
    }
}

impl std::error::Error for Error {}

/// A flow-control operation's result.
pub type Result<T> = std::result::Result<T, Error>;

/// A dense, stable index in `0..COUNT`, unique to each resource class.
pub trait Class: Copy + Send + Sync + 'static {
    /// Number of distinct resource classes.
    const COUNT: usize;

    /// Return this class's unique index, strictly below `COUNT`.
    fn index(self) -> usize;

    /// Default to secure erasure unless the class contains only public bytes.
    fn requires_wipe(self) -> bool {
        true
    }
}

/// A retry or timeout beyond the clock's range never expires.
#[derive(Clone, Copy)]
pub enum Deadline {
    At(Instant),

    Never,
}

impl Deadline {
    /// Keep an unrepresentable deadline distinct from an absent delay.
    pub fn after(now: Instant, delay: Duration) -> Self {
        now.checked_add(delay).map_or(Self::Never, Self::At)
    }

    /// Only finite deadlines can become eligible.
    pub fn elapsed(self, now: Instant) -> bool {
        matches!(self, Self::At(at) if now >= at)
    }
}

/// Caller-classified evidence, independent of application errors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdaptiveOutcome {
    /// Authenticated successful work provides recovery evidence.
    Verified,

    /// A failure attributable to the immediate peer opens its circuit.
    PeerFailure,

    /// No evidence should affect admission or peer recovery.
    Neutral,
}
