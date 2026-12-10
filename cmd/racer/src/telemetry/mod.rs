use crate::admission::AdmissionPolicy;
use crate::admission::ResourceClass;
use crate::error::Error;
use crate::error::Result;
use crate::model::AttemptId;
use crate::model::RequestId;
use crate::model::WorkerId;
use crate::runtime::RequestScope;
use crate::telemetry::primitives::Ring;
use crate::telemetry::primitives::SharedRing;
use std::fmt::Write;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::time::Duration;
use std::time::Instant;

mod diagnostics;
mod forensics;
mod health;
mod metrics;
pub mod primitives;
pub(crate) mod prometheus;
mod tracing;

pub(crate) use diagnostics::*;
pub use forensics::*;
pub use health::*;
pub use metrics::*;
#[cfg(test)]
pub(crate) use tracing::capture;
pub use tracing::init as init_tracing;

/// Threads the blocking diagnostics server takes from the thread budget.
pub const DIAGNOSTICS_THREADS: usize = 1;

/// Largest diagnostic response body. Responses are rendered in memory on the
/// blocking diagnostics thread rather than streamed through a worker.
pub const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

/// Largest `/debug/hardware` JSON body.
pub(crate) const HARDWARE_BODY_BYTES: usize = 64 * 1024 - 256;
const _: () = assert!(HARDWARE_BODY_BYTES <= MAX_RESPONSE_BYTES);

/// Owned, `Send` hardware discovery prepared on the control worker and run on
/// the diagnostics thread, so blocking sysfs reads never stall a worker.
pub(crate) type HardwareJob = Box<
    dyn FnOnce(
            &crate::hardware::Walk,
        ) -> std::result::Result<crate::hardware::Report, crate::hardware::Abort>
        + Send,
>;

/// Latest membership observation, published by the control worker and read by
/// the blocking diagnostics thread.
#[derive(Default)]
pub struct MembershipSnapshot {
    current: Mutex<Option<MembershipDiagnostic>>,
}

impl MembershipSnapshot {
    pub(crate) fn set(&self, diagnostic: MembershipDiagnostic) {
        *self.current.lock().unwrap_or_else(|e| e.into_inner()) = Some(diagnostic);
    }

    pub(crate) fn get(&self) -> Option<MembershipDiagnostic> {
        *self.current.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Fixed-size diagnostic, with exact decimal counters and no metric labels.
#[derive(Clone, Copy, Default)]
pub(crate) struct MembershipDiagnostic {
    pub accepted_sequence: u64,
    pub accepted_membership: u64,
    pub accepted_hash: [u8; 32],
    pub pending_sequence: u64,
    pub pending_membership: u64,
    pub expected_workers: usize,
    pub matching_workers: usize,
}
impl MembershipDiagnostic {
    pub(crate) fn fully_applied(&self) -> bool {
        self.accepted_sequence != 0
            && self.pending_sequence == 0
            && self.expected_workers != 0
            && self.matching_workers == self.expected_workers
    }
    fn write(&self, out: &mut impl Write) -> std::fmt::Result {
        write!(
            out,
            "accepted_sequence={} accepted_membership={} accepted_membership_hash=",
            self.accepted_sequence, self.accepted_membership
        )?;
        for byte in self.accepted_hash {
            write!(out, "{byte:02x}")?;
        }
        writeln!(
            out,
            " pending_sequence={} pending_membership={} expected_workers={} matching_workers={} fully_applied={}",
            self.pending_sequence,
            self.pending_membership,
            self.expected_workers,
            self.matching_workers,
            u8::from(self.fully_applied())
        )
    }
}

#[derive(Default)]
pub struct Telemetry {
    /// Latest membership, refreshed by the control worker.
    pub(crate) membership: OnceLock<Arc<MembershipSnapshot>>,
    /// Prepares live hardware discovery for `/debug/hardware`.
    pub(crate) hardware: OnceLock<Arc<dyn Fn() -> HardwareJob + Send + Sync>>,
    /// Effective startup sizing as JSON for `/debug/config`.
    pub(crate) config: OnceLock<Arc<str>>,
    pub failures: crate::telemetry::Failures,
    pub metrics: crate::telemetry::Metrics,
    pub health: crate::telemetry::Health,
}

impl Telemetry {
    /// Snapshot the telemetry sources the blocking diagnostics thread needs.
    pub(crate) fn diagnostics(
        &self,
        admission: flow_control::SharedQuotas<AdmissionPolicy>,
    ) -> crate::telemetry::Diagnostics {
        crate::telemetry::Diagnostics {
            membership: self.membership.get().cloned(),
            hardware: self.hardware.get().cloned(),
            config: self.config.get().cloned(),
            failures: self.failures.clone(),
            metrics: self.metrics.clone(),
            health: self.health.clone(),
            admission: Some(admission),
            admission_usable: true,
        }
    }
}
