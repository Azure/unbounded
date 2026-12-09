//! Prometheus metrics for the GPU helper.
//!
//! The GPU helper keeps its own counters and state. [`GpuTelemetry`] holds a
//! handle to it, attached once at startup, and reads it when `/metrics`
//! renders. GPU copy outcomes are counted by the client listener, including
//! on nodes with no GPU helper.

use crate::error::Error;
use crate::gpu::CopyOutcome;
use crate::gpu::GpuHelper;
use std::fmt::Write;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::Ordering;

/// How the dataplane answered a GPU copy request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GpuCopyOutcome {
    /// The copy completed (200).
    Done,
    /// The request, its descriptors, or its allocations were invalid (400,
    /// 405 or 431).
    Invalid,
    /// The helper is off or unavailable, an allocation is on a GPU it does
    /// not use, or the destination GPU cannot read the source GPU (501).
    Unsupported,
    /// Too many copies were open or queued, or the helper was busy (503).
    Overloaded,
    /// The request expired, was canceled, or the client went away. A copy
    /// already on the GPU still finishes.
    Canceled,
    /// The copy was submitted and failed; the destination holds unknown
    /// bytes (500).
    Unknown,
}

impl GpuCopyOutcome {
    pub const ALL: [Self; 6] = [
        Self::Done,
        Self::Invalid,
        Self::Unsupported,
        Self::Overloaded,
        Self::Canceled,
        Self::Unknown,
    ];

    /// Metric label value.
    pub fn label(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Invalid => "invalid",
            Self::Unsupported => "unsupported",
            Self::Overloaded => "overloaded",
            Self::Canceled => "canceled",
            Self::Unknown => "unknown",
        }
    }

    /// Classify how a copy request ended.
    pub fn classify(outcome: CopyOutcome) -> Self {
        match outcome {
            CopyOutcome::Done => Self::Done,
            CopyOutcome::Unknown => Self::Unknown,
            CopyOutcome::Untouched(
                Error::InvalidRequest
                | Error::InvalidRange
                | Error::MethodNotAllowed
                | Error::HeaderTooLarge,
            ) => Self::Invalid,
            CopyOutcome::Untouched(Error::NotImplemented) => Self::Unsupported,
            CopyOutcome::Untouched(Error::Canceled | Error::DeadlineExceeded) => Self::Canceled,
            CopyOutcome::Untouched(_) => Self::Overloaded,
        }
    }
}

/// Samples written without a GPU helper: `racer_gpu_enabled` and
/// `racer_gpu_standby`.
pub const BASE_SERIES: usize = 2;

/// GPU metric sources shared by every worker's metrics handle.
#[derive(Default)]
pub struct GpuTelemetry {
    helper: OnceLock<Arc<GpuHelper>>,
    slot: OnceLock<Arc<crate::gpu_slot::GpuSlot>>,
}

impl GpuTelemetry {
    /// Report this GPU helper. Later calls are ignored.
    pub fn attach_helper(&self, helper: Arc<GpuHelper>) {
        let _ = self.helper.set(helper);
    }

    /// Report the helper in `slot` once it starts, and standby until a
    /// request needs it. Reading never starts it. Later calls are ignored.
    pub fn attach_slot(&self, slot: Arc<crate::gpu_slot::GpuSlot>) {
        let _ = self.slot.set(slot);
    }

    /// Write every GPU series in Prometheus text format.
    pub fn write(&self, out: &mut impl Write) -> std::fmt::Result {
        let mut raw = String::new();
        self.write_raw(&mut raw)?;
        out.write_str(&crate::telemetry::prometheus::render_text(&raw))
    }

    /// Fixed-schema snapshot consumed by the `prometheus-client` collector.
    pub(crate) fn write_raw(&self, out: &mut impl Write) -> std::fmt::Result {
        let slot = self.slot.get();
        let helper = self
            .helper
            .get()
            .or_else(|| slot.and_then(|slot| slot.get()));
        writeln!(
            out,
            "# TYPE racer_gpu_enabled gauge\nracer_gpu_enabled {}",
            u8::from(helper.is_some())
        )?;
        // 1 while `RACER_ENABLE_GPU=auto` waits for a request that needs a
        // GPU; 0 once that start resolves either way.
        writeln!(
            out,
            "# TYPE racer_gpu_standby gauge\nracer_gpu_standby {}",
            u8::from(slot.is_some_and(|slot| slot.standby()))
        )?;
        let Some(helper) = helper else {
            return Ok(());
        };
        writeln!(out, "# TYPE racer_gpu_executor_queued gauge")?;
        for device in helper.devices() {
            writeln!(
                out,
                "racer_gpu_executor_queued{{ordinal=\"{}\"}} {}",
                device.ordinal,
                helper.queued(device.ordinal)
            )?;
        }
        let counters = helper.counters();
        for (name, kind, value) in [
            (
                "racer_gpu_executor_queue_full_total",
                "counter",
                counters.queue_full.load(Ordering::Relaxed),
            ),
            (
                "racer_gpu_open_requests",
                "gauge",
                helper.open_requests() as u64,
            ),
            (
                "racer_gpu_open_copies",
                "gauge",
                helper.open_copies() as u64,
            ),
            ("racer_gpu_leaked_resources", "gauge", helper.leaked()),
        ] {
            writeln!(out, "# TYPE {name} {kind}\n{name} {value}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(telemetry: &GpuTelemetry) -> String {
        let mut out = String::new();
        telemetry.write(&mut out).unwrap();
        out
    }

    #[test]
    fn copy_outcomes_map_to_bounded_labels() {
        use GpuCopyOutcome as O;
        for (outcome, expected) in [
            (CopyOutcome::Done, O::Done),
            (CopyOutcome::Unknown, O::Unknown),
            (CopyOutcome::Untouched(Error::InvalidRequest), O::Invalid),
            (CopyOutcome::Untouched(Error::MethodNotAllowed), O::Invalid),
            (CopyOutcome::Untouched(Error::HeaderTooLarge), O::Invalid),
            (
                CopyOutcome::Untouched(Error::NotImplemented),
                O::Unsupported,
            ),
            (CopyOutcome::Untouched(Error::Overloaded), O::Overloaded),
            (CopyOutcome::Untouched(Error::Unavailable), O::Overloaded),
            (CopyOutcome::Untouched(Error::Canceled), O::Canceled),
            (CopyOutcome::Untouched(Error::DeadlineExceeded), O::Canceled),
        ] {
            assert_eq!(O::classify(outcome), expected, "{outcome:?}");
        }
    }

    #[test]
    fn copy_outcomes_are_labeled_worker_counters() {
        let workers = crate::telemetry::Metrics::for_workers(2).unwrap();
        for outcome in GpuCopyOutcome::ALL {
            workers[0].record_gpu_copy(outcome);
            workers[1].record_gpu_copy(outcome);
            workers[1].record_gpu_copy(outcome);
        }
        let mut text = String::new();
        workers[0].write_prometheus(&mut text).unwrap();
        assert_eq!(
            text.matches("# TYPE racer_gpu_copies_total counter\n")
                .count(),
            1
        );
        for outcome in GpuCopyOutcome::ALL {
            assert_eq!(workers[0].gpu_copies(outcome), 3);
            assert!(text.contains(&format!(
                "racer_gpu_copies_total{{outcome=\"{}\"}} 3\n",
                outcome.label()
            )));
        }
        for name in [
            "racer_gpu_copy_bytes_total",
            "racer_gpu_copy_nanoseconds_count",
            "racer_gpu_copy_nanoseconds_sum",
        ] {
            assert!(text.contains(&format!("\n{name} 0\n")), "{name}\n{text}");
        }
    }

    #[test]
    fn without_a_helper_only_enabled_and_standby_render() {
        let telemetry = GpuTelemetry::default();
        let text = render(&telemetry);
        assert!(text.contains("racer_gpu_enabled 0\n"));
        assert!(text.contains("racer_gpu_standby 0\n"));
        assert_eq!(text.matches("# TYPE").count(), 2);
        assert_eq!(
            text.lines().filter(|l| !l.starts_with('#')).count(),
            BASE_SERIES
        );
    }

    #[test]
    /// A lazy slot reports standby without starting, then the helper once
    /// it starts.
    fn lazy_slot_reports_standby_then_helper() {
        use std::sync::atomic::AtomicUsize;
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let slot = Arc::new(crate::gpu_slot::GpuSlot::lazy(
            Box::new(move || {
                counted.fetch_add(1, Ordering::Relaxed);
                Ok(Some(crate::gpu::testing::helper(&[None])))
            }),
            Box::new(|_| {}),
        ));
        let telemetry = GpuTelemetry::default();
        telemetry.attach_slot(slot.clone());
        let text = render(&telemetry);
        assert!(text.contains("racer_gpu_enabled 0\n"));
        assert!(text.contains("racer_gpu_standby 1\n"));
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        assert!(futures::executor::block_on(slot.get_or_start()).is_some());
        let text = render(&telemetry);
        assert!(text.contains("racer_gpu_enabled 1\n"));
        assert!(text.contains("racer_gpu_standby 0\n"));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn with_a_helper_every_gpu_series_renders() {
        let helper = crate::gpu::testing::helper(&[None]);
        helper.counters().queue_full.fetch_add(1, Ordering::Relaxed);
        let telemetry = GpuTelemetry::default();
        telemetry.attach_helper(helper.clone());
        let (id, fd) = crate::gpu::testing::import(&helper, 0);
        let text = render(&telemetry);
        for name in [
            "racer_gpu_enabled",
            "racer_gpu_standby",
            "racer_gpu_executor_queued",
            "racer_gpu_executor_queue_full_total",
            "racer_gpu_open_requests",
            "racer_gpu_open_copies",
            "racer_gpu_leaked_resources",
        ] {
            assert!(text.contains(&format!("# TYPE {name} ")), "{name}\n{text}");
        }
        assert!(text.contains("racer_gpu_enabled 1\n"));
        assert!(text.contains("racer_gpu_executor_queue_full_total 1\n"));
        assert!(text.contains("racer_gpu_open_requests 1\n"), "{text}");
        assert!(text.contains("racer_gpu_open_copies 0\n"), "{text}");
        let (reply, done) = futures::channel::oneshot::channel();
        helper.release(id, Some(reply)).unwrap();
        assert_eq!(futures::executor::block_on(done).unwrap(), Ok(()));
        let text = render(&telemetry);
        assert!(text.contains("racer_gpu_open_requests 0\n"), "{text}");
        drop(fd);
    }
}
