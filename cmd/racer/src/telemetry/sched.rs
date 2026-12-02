//! Scheduler statistics for Racer's I/O, crypto, and RDMA owner threads.
//!
//! Linux reports each thread's time on a CPU, time spent runnable waiting for
//! a CPU, and timeslices run in `/proc/self/task/<tid>/schedstat`. Threads
//! register here when they start and are summed by role when `/metrics`
//! renders. A thread that exits adds its final reading to its role's retired
//! total under the same lock a scrape holds, so it is never counted twice or
//! dropped and the counters never go down. Nothing is sampled between scrapes.

use crate::telemetry::primitives::metrics::Exposition;
use std::io::Read;
use std::marker::PhantomData;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;

/// The kind of thread a registration counts as.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Role {
    /// An I/O lane (`racer-io-*`).
    Io,
    /// A crypto helper (`racer-crypto-*`).
    Crypto,
    /// The node's RDMA owner (`racer-rdma-owner`).
    RdmaOwner,
}

impl Role {
    const ALL: [Self; 3] = [Self::Io, Self::Crypto, Self::RdmaOwner];

    /// Metric label value.
    fn label(self) -> &'static str {
        match self {
            Self::Io => "io",
            Self::Crypto => "crypto",
            Self::RdmaOwner => "rdma_owner",
        }
    }
}

const FAMILIES: Exposition<3> = Exposition::new([
    ("racer_thread_cpu_nanoseconds_total", "counter"),
    ("racer_thread_runqueue_wait_nanoseconds_total", "counter"),
    ("racer_thread_timeslices_total", "counter"),
]);

/// Largest schedstat file read. Three decimal `u64` fields fit in 63 bytes.
const MAX_BYTES: u64 = 128;

/// The calling thread's schedstat file.
const THREAD_SELF: &str = "/proc/thread-self/schedstat";

/// One schedstat reading, or a sum of readings.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Sample {
    cpu_ns: u64,
    wait_ns: u64,
    timeslices: u64,
}

impl Sample {
    /// What accumulated since `start`, an earlier reading of the same thread.
    fn since(self, start: Self) -> Self {
        Self {
            cpu_ns: self.cpu_ns.saturating_sub(start.cpu_ns),
            wait_ns: self.wait_ns.saturating_sub(start.wait_ns),
            timeslices: self.timeslices.saturating_sub(start.timeslices),
        }
    }

    /// Add with wrapping arithmetic; Prometheus reads a wrap as a counter reset.
    fn add(&mut self, other: Self) {
        self.cpu_ns = self.cpu_ns.wrapping_add(other.cpu_ns);
        self.wait_ns = self.wait_ns.wrapping_add(other.wait_ns);
        self.timeslices = self.timeslices.wrapping_add(other.timeslices);
    }
}

struct Registry {
    /// Registered threads still running: role, thread ID, and the reading
    /// taken at registration.
    live: Vec<(Role, libc::pid_t, Sample)>,
    /// Totals of exited threads by role, `None` until one was read.
    retired: Option<[Sample; 3]>,
}

static REGISTRY: Mutex<Registry> = Mutex::new(Registry {
    live: Vec::new(),
    retired: None,
});

fn registry() -> MutexGuard<'static, Registry> {
    REGISTRY.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Keeps the registering thread counted until dropped on that thread.
#[must_use = "dropping the registration stops counting the thread"]
pub(crate) struct Registration {
    tid: libc::pid_t,
    /// Not `Send`: the drop reads the registering thread's own schedstat.
    _thread: PhantomData<*const ()>,
}

/// Count the calling thread's scheduler time from now under `role`, until the
/// returned registration drops.
pub(crate) fn register(role: Role) -> Registration {
    // SAFETY: gettid has no pointer arguments.
    let tid = unsafe { libc::syscall(libc::SYS_gettid) } as libc::pid_t;
    let start = read(THREAD_SELF).unwrap_or_default();
    registry().live.push((role, tid, start));
    Registration {
        tid,
        _thread: PhantomData,
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        let mut registry = registry();
        let Some(index) = registry.live.iter().position(|entry| entry.1 == self.tid) else {
            return;
        };
        let (role, _, start) = registry.live.swap_remove(index);
        if let Some(end) = read(THREAD_SELF) {
            registry.retired.get_or_insert_default()[role as usize].add(end.since(start));
        }
    }
}

/// Write the per-role scheduler counters, or nothing when no registered
/// thread's schedstat was ever readable.
pub(crate) fn write(out: &mut impl std::fmt::Write) -> std::fmt::Result {
    write_totals(out, totals())
}

/// Retired totals plus every readable live thread, by role.
fn totals() -> Option<[Sample; 3]> {
    let registry = registry();
    let mut totals = registry.retired;
    for &(role, tid, start) in &registry.live {
        if let Some(now) = read(&format!("/proc/self/task/{tid}/schedstat")) {
            totals.get_or_insert_default()[role as usize].add(now.since(start));
        }
    }
    totals
}

fn write_totals(out: &mut impl std::fmt::Write, totals: Option<[Sample; 3]>) -> std::fmt::Result {
    let Some(totals) = totals else {
        return Ok(());
    };
    FAMILIES.write_labeled(
        out,
        "role",
        Role::ALL.map(Role::label),
        totals.map(|sample| [sample.cpu_ns, sample.wait_ns, sample.timeslices]),
    )
}

fn read(path: &str) -> Option<Sample> {
    let mut text = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX_BYTES)
        .read_to_string(&mut text)
        .ok()?;
    parse(&text)
}

/// Parse a schedstat line: nanoseconds on a CPU, nanoseconds waiting on a
/// runqueue, and timeslices run. Fields a later kernel appends are ignored.
fn parse(text: &str) -> Option<Sample> {
    let mut fields = text.split_ascii_whitespace().map(str::parse::<u64>);
    Some(Sample {
        cpu_ns: fields.next()?.ok()?,
        wait_ns: fields.next()?.ok()?,
        timeslices: fields.next()?.ok()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_reads_three_fields_and_rejects_malformed_lines() {
        let sample = Sample {
            cpu_ns: 123456789,
            wait_ns: 4567,
            timeslices: 89,
        };
        assert_eq!(parse("123456789 4567 89\n"), Some(sample));
        assert_eq!(parse("  123456789\t4567   89  \n\n"), Some(sample));
        assert_eq!(parse("123456789 4567 89 7\n"), Some(sample));
        assert_eq!(
            parse(&format!("{} 0 0\n", u64::MAX)).map(|s| s.cpu_ns),
            Some(u64::MAX)
        );
        for malformed in [
            "",
            "\n",
            "1 2",
            "1 2\n",
            "1 x 3",
            "-1 2 3",
            "1.5 2 3",
            "18446744073709551616 0 0",
        ] {
            assert_eq!(parse(malformed), None, "{malformed:?}");
        }
    }

    #[test]
    fn samples_subtract_saturating_and_add_wrapping() {
        let start = Sample {
            cpu_ns: 10,
            wait_ns: 20,
            timeslices: 3,
        };
        let end = Sample {
            cpu_ns: 15,
            wait_ns: 5,
            timeslices: 4,
        };
        assert_eq!(
            end.since(start),
            Sample {
                cpu_ns: 5,
                wait_ns: 0,
                timeslices: 1,
            }
        );
        let mut total = Sample {
            cpu_ns: u64::MAX,
            ..Sample::default()
        };
        total.add(end);
        assert_eq!(total.cpu_ns, 14);
        assert_eq!(total.wait_ns, 5);
    }

    #[test]
    fn render_writes_one_type_line_and_every_role_per_family() {
        let mut output = String::new();
        let sample = |base| Sample {
            cpu_ns: base,
            wait_ns: base + 1,
            timeslices: base + 2,
        };
        write_totals(&mut output, Some([sample(10), sample(20), sample(30)])).unwrap();
        assert_eq!(
            output,
            "# TYPE racer_thread_cpu_nanoseconds_total counter\n\
             racer_thread_cpu_nanoseconds_total{role=\"io\"} 10\n\
             racer_thread_cpu_nanoseconds_total{role=\"crypto\"} 20\n\
             racer_thread_cpu_nanoseconds_total{role=\"rdma_owner\"} 30\n\
             # TYPE racer_thread_runqueue_wait_nanoseconds_total counter\n\
             racer_thread_runqueue_wait_nanoseconds_total{role=\"io\"} 11\n\
             racer_thread_runqueue_wait_nanoseconds_total{role=\"crypto\"} 21\n\
             racer_thread_runqueue_wait_nanoseconds_total{role=\"rdma_owner\"} 31\n\
             # TYPE racer_thread_timeslices_total counter\n\
             racer_thread_timeslices_total{role=\"io\"} 12\n\
             racer_thread_timeslices_total{role=\"crypto\"} 22\n\
             racer_thread_timeslices_total{role=\"rdma_owner\"} 32\n"
        );
    }

    #[test]
    fn render_omits_the_section_when_nothing_was_readable() {
        let mut output = String::new();
        write_totals(&mut output, None).unwrap();
        assert!(output.is_empty());
    }

    #[test]
    fn exited_threads_keep_their_time_in_role_totals() {
        if read(THREAD_SELF).is_none() {
            eprintln!("skipping: {THREAD_SELF} is not readable");
            return;
        }
        // Other tests may register threads concurrently, so compare this
        // thread's contribution against a lower bound, not exact totals.
        let before = totals().unwrap_or_default();
        let (tid, ran) = std::thread::spawn(|| {
            let registration = register(Role::Crypto);
            let start = read(THREAD_SELF).unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(20);
            while std::time::Instant::now() < deadline {
                std::hint::spin_loop();
            }
            let end = read(THREAD_SELF).unwrap();
            let tid = registration.tid;
            assert!(registry().live.iter().any(|entry| entry.1 == tid));
            drop(registration);
            (tid, end.since(start))
        })
        .join()
        .unwrap();
        assert!(!registry().live.iter().any(|entry| entry.1 == tid));
        let after = totals().unwrap();
        let crypto = Role::Crypto as usize;
        assert!(after[crypto].cpu_ns >= before[crypto].cpu_ns + ran.cpu_ns);
        assert!(after[crypto].wait_ns >= before[crypto].wait_ns + ran.wait_ns);
        assert!(after[crypto].timeslices >= before[crypto].timeslices + ran.timeslices);
        for (after, before) in after.iter().zip(before) {
            assert!(after.cpu_ns >= before.cpu_ns);
            assert!(after.wait_ns >= before.wait_ns);
            assert!(after.timeslices >= before.timeslices);
        }
        let mut output = String::new();
        write(&mut output).unwrap();
        assert!(output.contains("racer_thread_cpu_nanoseconds_total{role=\"crypto\"} "));
    }

    #[test]
    fn unreadable_threads_are_skipped() {
        assert_eq!(read("/proc/self/task/0/schedstat"), None);
        assert_eq!(read("/nonexistent/schedstat"), None);
    }
}
