//! Prometheus metrics for `gpu-read`.
//!
//! The GPU helper keeps its own counters and state. [`GpuTelemetry`] holds a
//! handle to it, attached once at startup, and reads it when `/metrics`
//! renders. Request outcomes are counted by the client listener, including
//! on nodes with no GPU helper.

use crate::error::Error;
use crate::gpu::GpuHelper;
use std::fmt::Write;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::Ordering;

/// How the dataplane answered a `gpu-read` request head.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GpuReadOutcome {
    /// The allocation was imported on a GPU and the read proceeds.
    Gpu,
    /// `gpu-read` is off on this node (501).
    NotEnabled,
    /// The allocation is on a GPU the dataplane cannot use, or the
    /// `Racer-Gpu-Uuid` header names a GPU it did not find (501).
    WrongDevice,
    /// Too many open requests or no GPU memory (503).
    Busy,
    /// The request or its handle was invalid (400).
    Invalid,
    /// Any other failure.
    Failed,
}

impl GpuReadOutcome {
    pub const ALL: [Self; 6] = [
        Self::Gpu,
        Self::NotEnabled,
        Self::WrongDevice,
        Self::Busy,
        Self::Invalid,
        Self::Failed,
    ];

    /// Metric label value.
    pub fn label(self) -> &'static str {
        match self {
            Self::Gpu => "gpu",
            Self::NotEnabled => "not_enabled",
            Self::WrongDevice => "wrong_device",
            Self::Busy => "busy",
            Self::Invalid => "invalid",
            Self::Failed => "failed",
        }
    }

    /// Classify the result of opening a `gpu-read` sink. `gpu` says whether
    /// this node serves `gpu-read` at all.
    pub fn classify(result: Result<(), Error>, gpu: bool) -> Self {
        match result {
            Ok(()) => Self::Gpu,
            Err(Error::NotImplemented) if !gpu => Self::NotEnabled,
            Err(Error::NotImplemented) => Self::WrongDevice,
            Err(Error::Overloaded) => Self::Busy,
            Err(Error::InvalidRequest | Error::InvalidRange) => Self::Invalid,
            Err(_) => Self::Failed,
        }
    }
}

/// Samples written without a GPU helper: `racer_gpu_enabled` and
/// `racer_gpu_standby`. Request outcomes are worker-sharded `Event` counters.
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

    /// Report the helper in `slot` once it starts, and standby until the
    /// first `gpu-read` resolves it. Reading never starts it. Later calls are
    /// ignored.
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
        // 1 while `RACER_ENABLE_GPU=auto` waits for the first `gpu-read`
        // before touching any GPU; 0 once that start resolves either way.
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
                "racer_gpu_read_pages_total",
                "counter",
                counters.plaintext.load(Ordering::Relaxed),
            ),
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
    fn classify_maps_errors_to_bounded_outcomes() {
        use GpuReadOutcome as O;
        assert_eq!(O::classify(Ok(()), true), O::Gpu);
        assert_eq!(
            O::classify(Err(Error::NotImplemented), false),
            O::NotEnabled
        );
        assert_eq!(
            O::classify(Err(Error::NotImplemented), true),
            O::WrongDevice
        );
        assert_eq!(O::classify(Err(Error::Overloaded), true), O::Busy);
        assert_eq!(O::classify(Err(Error::InvalidRequest), true), O::Invalid);
        assert_eq!(O::classify(Err(Error::InvalidRange), true), O::Invalid);
        assert_eq!(O::classify(Err(Error::Unavailable), true), O::Failed);
    }

    #[test]
    fn without_a_helper_only_enabled_and_standby_render() {
        let telemetry = GpuTelemetry::default();
        let text = render(&telemetry);
        assert!(!text.contains("racer_gpu_read_requests_total"));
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
        assert!(text.contains("racer_gpu_read_pages_total"));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn request_outcomes_are_labeled_worker_counters_that_wrap() {
        let workers = crate::telemetry::Metrics::for_workers(2).unwrap();
        for outcome in GpuReadOutcome::ALL {
            workers[0].record_gpu_request(outcome);
            workers[1].record_gpu_request(outcome);
            workers[1].record_gpu_request(outcome);
        }
        let mut text = String::new();
        workers[0].write_prometheus(&mut text).unwrap();
        assert_eq!(
            text.matches("# TYPE racer_gpu_read_requests_total counter\n")
                .count(),
            1
        );
        for outcome in GpuReadOutcome::ALL {
            assert_eq!(workers[0].gpu_requests(outcome), 3);
            assert!(text.contains(&format!(
                "racer_gpu_read_requests_total{{outcome=\"{}\"}} 3\n",
                outcome.label()
            )));
        }
        workers[0].record_gpu_request(GpuReadOutcome::Busy);
        workers[1].record(crate::telemetry::Event::GpuReadBusy, u64::MAX - 3);
        assert_eq!(workers[0].gpu_requests(GpuReadOutcome::Busy), 0);
    }

    #[test]
    fn with_a_helper_every_gpu_series_renders() {
        let helper = crate::gpu::testing::helper(&[None]);
        helper.counters().plaintext.fetch_add(2, Ordering::Relaxed);
        helper.counters().queue_full.fetch_add(1, Ordering::Relaxed);
        let telemetry = GpuTelemetry::default();
        telemetry.attach_helper(helper);
        let text = render(&telemetry);
        for name in [
            "racer_gpu_enabled",
            "racer_gpu_standby",
            "racer_gpu_executor_queued",
            "racer_gpu_read_pages_total",
            "racer_gpu_executor_queue_full_total",
            "racer_gpu_open_requests",
            "racer_gpu_leaked_resources",
        ] {
            assert!(text.contains(&format!("# TYPE {name} ")), "{name}\n{text}");
        }
        assert!(text.contains("racer_gpu_enabled 1\n"));
        assert!(text.contains("racer_gpu_read_pages_total 2\n"));
        assert!(text.contains("racer_gpu_executor_queue_full_total 1\n"));
    }
}
