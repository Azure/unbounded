//! Explicit policy for the submitting thread's shared io-wq pool.
use crate::{Error, Result};
use io_uring::{IoUring, opcode};
use std::{collections::BTreeSet, os::fd::AsRawFd, sync::Once};

/// Helper placement and CPU budget for one submitting thread, not one ring.
/// All configured rings on a thread must use the same policy and ring budgets.
/// Generic reactors leave it alone and inherit an already configured thread pool.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IowqConfig {
    cpus: BTreeSet<usize>,
    cpu_budget: u32,
}

impl IowqConfig {
    /// Use `cpu_budget` CPUs' worth of bounded helper concurrency within `cpus`.
    /// The budget can be smaller than the mask when several lane pools share
    /// a NUMA-local set. Neither the budget nor the mask may be empty.
    pub fn new(cpu_budget: u32, cpus: BTreeSet<usize>) -> Result<Self> {
        crate::pin::mask_of(&cpus)?;
        if cpu_budget == 0 || cpu_budget as usize > cpus.len() || cpu_budget > i32::MAX as u32 / 4 {
            return Err(Error::InvalidConfiguration);
        }
        Ok(Self { cpus, cpu_budget })
    }

    /// CPUs requested for both worker categories.
    pub fn cpus(&self) -> &BTreeSet<usize> {
        &self.cpus
    }

    /// CPU capacity assigned to this submitting thread's pool.
    pub fn cpu_budget(&self) -> u32 {
        self.cpu_budget
    }

    fn max_workers(&self, sq_entries: u32, queue_entries: u32) -> [u32; 2] {
        // Linux's bounded-worker default uses min(SQ, 4 * online CPUs).
        // Substitute the configured CPU budget. Unbounded work can block
        // indefinitely, so allow every admitted operation a worker rather than
        // imposing an unmeasured socket concurrency limit. SQ size is not an
        // in-flight limit: ring shrinkage or the kernel maximum clamp must not
        // lower this second cap. Zero means "do not change", not "disable".
        [
            sq_entries.min(queue_entries).min(4 * self.cpu_budget),
            queue_entries,
        ]
    }
}

/// Setup facts, not live worker counts. Another ring on the same thread can
/// subsequently change the shared pool; RLIMIT_NPROC may further lower caps.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IowqState {
    /// Requested [bounded, unbounded] maxima, based on CPU and ring budgets.
    pub max_workers: [u32; 2],
    /// The kernel accepted the maxima registration.
    pub limits_registered: bool,
    /// The kernel accepted the affinity registration.
    pub affinity_registered: bool,
}

/// Syscalls are injectable so fallback and fatal failures need no kernel support.
trait Registration {
    fn initialize(&mut self) -> std::io::Result<()>;
    fn max_workers(&mut self, values: &mut [u32; 2]) -> std::io::Result<()>;
    fn affinity(&mut self, cpus: &BTreeSet<usize>) -> std::io::Result<()>;
}

impl Registration for IoUring {
    fn initialize(&mut self) -> std::io::Result<()> {
        // IOWQ_AFF returns EINVAL until this thread has an io-wq context.
        // An empty enter does not create it. Submit a pointer-free, non-ASYNC
        // NOP on this fresh ring before registering, never real application I/O.
        // SAFETY: NOP has no borrowed resources and the fresh SQ has space.
        unsafe { self.submission().push(&opcode::Nop::new().build()) }
            .expect("a fresh ring has space for one NOP");
        loop {
            match self.submit_and_wait(1) {
                Err(error) if error.raw_os_error() == Some(libc::EINTR) => continue,
                Err(error) => return Err(error),
                Ok(_) => (),
            }
            if let Some(cqe) = self.completion().next() {
                return if cqe.result() < 0 {
                    Err(std::io::Error::from_raw_os_error(-cqe.result()))
                } else {
                    Ok(())
                };
            }
        }
    }

    fn max_workers(&mut self, values: &mut [u32; 2]) -> std::io::Result<()> {
        self.submitter().register_iowq_max_workers(values)
    }

    fn affinity(&mut self, cpus: &BTreeSet<usize>) -> std::io::Result<()> {
        if cpus
            .last()
            .is_some_and(|cpu| *cpu < libc::CPU_SETSIZE as usize)
        {
            // SAFETY: all-zero is an empty CPU set and each index fits it.
            let mut mask: libc::cpu_set_t = unsafe { std::mem::zeroed() };
            for &cpu in cpus {
                unsafe { libc::CPU_SET(cpu, &mut mask) };
            }
            return self.submitter().register_iowq_aff(&mask);
        }
        // The crate's helper only accepts a fixed cpu_set_t. Use the same
        // registration with a sized, word-aligned mask for CPU IDs >= 1024.
        let mask = crate::pin::mask_of(cpus).map_err(std::io::Error::other)?;
        const REGISTER_IOWQ_AFF: libc::c_uint = 17;
        // SAFETY: the ring fd is live; the kernel only reads the sized mask.
        let result = unsafe {
            libc::syscall(
                libc::SYS_io_uring_register,
                self.as_raw_fd(),
                REGISTER_IOWQ_AFF,
                mask.as_ptr(),
                std::mem::size_of_val(mask.as_slice()) as libc::c_uint,
            )
        };
        if result < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

fn register(result: std::io::Result<()>, unsupported: impl FnOnce(i32)) -> Result<bool> {
    match result {
        Ok(()) => Ok(true),
        Err(error) => match error.raw_os_error() {
            Some(errno @ (libc::EINVAL | libc::EOPNOTSUPP)) => {
                unsupported(errno);
                Ok(false)
            }
            _ => Err(Error::from_io(error)),
        },
    }
}

fn configure_with(
    ring: &mut impl Registration,
    sq_entries: u32,
    queue_entries: u32,
    config: &IowqConfig,
    mut unsupported: impl FnMut(&'static str, i32),
) -> Result<IowqState> {
    if sq_entries == 0 || queue_entries == 0 || queue_entries > i32::MAX as u32 {
        return Err(Error::InvalidConfiguration);
    }
    ring.initialize().map_err(Error::from_io)?;
    let max_workers = config.max_workers(sq_entries, queue_entries);
    // The syscall overwrites this array with the PREVIOUS, not applied, caps.
    let mut previous = max_workers;
    let limits_registered = register(ring.max_workers(&mut previous), |errno| {
        unsupported("max-workers", errno);
    })?;
    // Still attempt affinity if the kernel does not support worker limits,
    // and retain successful limits if affinity is unsupported (or vice versa).
    let affinity_registered = register(ring.affinity(&config.cpus), |errno| {
        unsupported("affinity", errno);
    })?;
    Ok(IowqState {
        max_workers,
        limits_registered,
        affinity_registered,
    })
}

struct Warnings {
    limits: Once,
    affinity: Once,
}

impl Warnings {
    const fn new() -> Self {
        Self {
            limits: Once::new(),
            affinity: Once::new(),
        }
    }

    fn unsupported(&self, operation: &str, log: impl FnOnce()) {
        let warning = if operation == "max-workers" {
            &self.limits
        } else {
            &self.affinity
        };
        warning.call_once(log);
    }
}

pub(super) fn configure(
    ring: &mut IoUring,
    queue_entries: u32,
    config: &IowqConfig,
) -> Result<IowqState> {
    static WARNINGS: Warnings = Warnings::new();
    let sq_entries = ring.params().sq_entries();
    configure_with(
        ring,
        sq_entries,
        queue_entries,
        config,
        |operation, errno| {
            WARNINGS.unsupported(operation, || log_unsupported(operation, errno));
        },
    )
}

fn log_unsupported(operation: &str, errno: i32) {
    eprintln!(
        "racer: io-wq {} registration unsupported ({}); continuing without this constraint",
        operation,
        std::io::Error::from_raw_os_error(errno),
    );
}

#[cfg(test)]
#[path = "../../../tests/support/iowq.rs"]
mod observation;

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Eq, PartialEq)]
    enum Call {
        Initialize,
        Limits([u32; 2]),
        Affinity(BTreeSet<usize>),
    }

    #[derive(Default)]
    struct Fake {
        calls: Vec<Call>,
        initialize_error: Option<i32>,
        limits_error: Option<i32>,
        affinity_error: Option<i32>,
    }

    fn outcome(errno: Option<i32>) -> std::io::Result<()> {
        errno.map_or(Ok(()), |errno| {
            Err(std::io::Error::from_raw_os_error(errno))
        })
    }

    impl Registration for Fake {
        fn initialize(&mut self) -> std::io::Result<()> {
            self.calls.push(Call::Initialize);
            outcome(self.initialize_error)
        }

        fn max_workers(&mut self, values: &mut [u32; 2]) -> std::io::Result<()> {
            self.calls.push(Call::Limits(*values));
            *values = [128, 65536];
            outcome(self.limits_error)
        }

        fn affinity(&mut self, cpus: &BTreeSet<usize>) -> std::io::Result<()> {
            self.calls.push(Call::Affinity(cpus.clone()));
            outcome(self.affinity_error)
        }
    }

    #[test]
    fn derives_both_categories_from_cpu_budget_and_actual_sq() {
        let cpus = BTreeSet::from([3, 64, 1024]);
        for (budget, sq, entries, expected) in [
            (1, 64, 32, [4, 32]),
            (2, 64, 32, [8, 32]),
            (2, 4, 64, [4, 64]),
            (1, 2, 1, [1, 1]),
            // A clamped ring uses its actual SQ for the bounded cap and keeps
            // the unclamped queue as the unbounded cap.
            (1, 32768, 65536, [4, 65536]),
        ] {
            let config = IowqConfig::new(budget, cpus.clone()).unwrap();
            let mut ring = Fake::default();
            let state = configure_with(&mut ring, sq, entries, &config, |_, _| panic!("supported"))
                .unwrap();
            assert_eq!(
                state,
                IowqState {
                    max_workers: expected,
                    limits_registered: true,
                    affinity_registered: true,
                }
            );
            assert_eq!(
                ring.calls,
                [
                    Call::Initialize,
                    Call::Limits(expected),
                    Call::Affinity(cpus.clone()),
                ]
            );
            assert_eq!(config.cpu_budget(), budget);
            assert_eq!(config.cpus(), &cpus);
        }
    }

    #[test]
    fn rejects_empty_invalid_or_unrepresentable_configuration() {
        for (budget, cpus) in [
            (0, BTreeSet::from([0])),
            (1, BTreeSet::new()),
            (2, BTreeSet::from([0])),
            (u32::MAX, BTreeSet::from([0])),
            (1, BTreeSet::from([crate::pin::MAX_CPU + 1])),
        ] {
            assert_eq!(
                IowqConfig::new(budget, cpus),
                Err(Error::InvalidConfiguration)
            );
        }
        let config = IowqConfig::new(1, BTreeSet::from([0])).unwrap();
        for (sq, entries) in [(0, 8), (16, 0), (16, u32::MAX)] {
            let mut ring = Fake::default();
            assert_eq!(
                configure_with(&mut ring, sq, entries, &config, |_, _| panic!()),
                Err(Error::InvalidConfiguration)
            );
            assert!(ring.calls.is_empty());
        }
    }

    #[test]
    fn unsupported_registrations_are_independent_and_observable() {
        let config = IowqConfig::new(1, BTreeSet::from([7, 65])).unwrap();
        for limits_error in [None, Some(libc::EINVAL), Some(libc::EOPNOTSUPP)] {
            for affinity_error in [None, Some(libc::EINVAL), Some(libc::EOPNOTSUPP)] {
                let mut ring = Fake {
                    limits_error,
                    affinity_error,
                    ..Fake::default()
                };
                let mut warnings = Vec::new();
                let state = configure_with(&mut ring, 16, 8, &config, |operation, errno| {
                    warnings.push((operation, errno));
                })
                .unwrap();
                assert_eq!(state.max_workers, [4, 8]);
                assert_eq!(state.limits_registered, limits_error.is_none());
                assert_eq!(state.affinity_registered, affinity_error.is_none());
                let expected = limits_error
                    .map(|errno| ("max-workers", errno))
                    .into_iter()
                    .chain(affinity_error.map(|errno| ("affinity", errno)))
                    .collect::<Vec<_>>();
                assert_eq!(warnings, expected);
                assert_eq!(ring.calls.len(), 3, "always attempt both constraints");
            }
        }
    }

    #[test]
    fn unsupported_warnings_are_once_per_constraint_not_once_per_ring() {
        let config = IowqConfig::new(1, BTreeSet::from([0])).unwrap();
        let warnings = Warnings::new();
        let mut logged = Vec::new();
        for errno in [libc::EINVAL, libc::EOPNOTSUPP, libc::EINVAL] {
            let mut ring = Fake {
                limits_error: Some(errno),
                affinity_error: Some(errno),
                ..Fake::default()
            };
            configure_with(&mut ring, 16, 8, &config, |operation, _| {
                warnings.unsupported(operation, || logged.push(operation));
            })
            .unwrap();
        }
        assert_eq!(logged, ["max-workers", "affinity"]);
    }

    #[test]
    fn other_registration_failures_are_fatal_without_retry() {
        let config = IowqConfig::new(1, BTreeSet::from([0])).unwrap();
        for errno in [
            libc::EPERM,
            libc::EACCES,
            libc::ENOSYS,
            libc::ENOMEM,
            libc::EFAULT,
            libc::EBADF,
            libc::EINTR,
        ] {
            for stage in 0..3 {
                let mut ring = Fake {
                    initialize_error: (stage == 0).then_some(errno),
                    limits_error: (stage == 1).then_some(errno),
                    affinity_error: (stage == 2).then_some(errno),
                    ..Fake::default()
                };
                assert_eq!(
                    configure_with(&mut ring, 16, 8, &config, |_, _| panic!()),
                    Err(Error::Os(errno))
                );
                assert_eq!(ring.calls.len(), stage + 1);
            }
        }
        // EINVAL from context initialization is not a feature probe failure.
        let mut ring = Fake {
            initialize_error: Some(libc::EINVAL),
            ..Fake::default()
        };
        assert_eq!(
            configure_with(&mut ring, 16, 8, &config, |_, _| panic!()),
            Err(Error::Os(libc::EINVAL))
        );
        assert_eq!(
            register(Err(std::io::Error::other("opaque failure")), |_| panic!()),
            Err(Error::Io)
        );
    }

    fn optional_kernel_ring<T>(
        setup: std::io::Result<T>,
        require: std::result::Result<String, std::env::VarError>,
    ) -> std::io::Result<Option<T>> {
        match setup {
            Err(error)
                if matches!(
                    error.raw_os_error(),
                    Some(libc::ENOSYS | libc::EPERM | libc::EACCES)
                ) && require.as_deref() != Ok("1") =>
            {
                eprintln!("io_uring kernel test unavailable: {error}");
                Ok(None)
            }
            result => result.map(Some),
        }
    }

    #[test]
    fn kernel_ring_availability_only_requires_exact_one() {
        use std::{env::VarError, ffi::OsString, os::unix::ffi::OsStringExt};

        for (require, mandatory) in [
            (Err(VarError::NotPresent), false),
            (Ok("0".into()), false),
            (Ok("1".into()), true),
            (Ok("other".into()), false),
            (Ok(String::new()), false),
            (
                Err(VarError::NotUnicode(OsString::from_vec(vec![0xff]))),
                false,
            ),
        ] {
            assert_eq!(
                optional_kernel_ring(Ok(7), require.clone()).unwrap(),
                Some(7),
                "{require:?}"
            );
            for (errno, unavailable) in [
                (libc::ENOSYS, true),
                (libc::EPERM, true),
                (libc::EACCES, true),
                (libc::EINVAL, false),
                (libc::EOPNOTSUPP, false),
                (libc::ENOMEM, false),
                (libc::EMFILE, false),
            ] {
                let result = optional_kernel_ring::<()>(
                    Err(std::io::Error::from_raw_os_error(errno)),
                    require.clone(),
                );
                if unavailable && !mandatory {
                    assert_eq!(result.unwrap(), None, "{require:?}, errno {errno}");
                } else {
                    assert_eq!(
                        result.unwrap_err().raw_os_error(),
                        Some(errno),
                        "{require:?}, errno {errno}"
                    );
                }
            }
            let error = optional_kernel_ring::<()>(
                Err(std::io::Error::other("unexpected setup failure")),
                require,
            )
            .unwrap_err();
            assert_eq!(error.to_string(), "unexpected setup failure");
        }
    }

    #[test]
    fn real_thread_pool_preserves_limits_across_rings_and_constrains_workers() {
        if !observation::isolated() {
            return;
        }
        assert!(observation::worker_masks().unwrap().is_empty());
        // Separate thread: do not modify a test harness thread's shared pool.
        std::thread::spawn(|| {
            let cpu = *crate::pin::current_cpus().unwrap().first().unwrap();
            crate::pin::pin_cpu(cpu).unwrap();
            let Some(mut ring) =
                optional_kernel_ring(IoUring::new(8), std::env::var("RUNTIME_REQUIRE_IO_URING"))
                    .expect("io_uring setup failed")
            else {
                return;
            };
            let config = IowqConfig::new(1, BTreeSet::from([cpu])).unwrap();
            let state = configure(&mut ring, 8, &config).unwrap();
            assert_eq!(state.max_workers, [4, 8]);
            if !state.limits_registered || !state.affinity_registered {
                return;
            }
            let mut query = [0; 2];
            ring.submitter()
                .register_iowq_max_workers(&mut query)
                .unwrap();
            assert!(query[0] > 0 && query[0] <= 4);
            assert!(query[1] > 0 && query[1] <= 8);

            // An unconfigured second ring on the same thread uses this pool;
            // querying through it must not reveal a separate default budget.
            let generic = crate::Reactor::new(
                crate::Driver::Uring,
                super::super::Config::new(16),
                crate::WorkerCtx::host(),
            )
            .unwrap();
            assert_eq!(generic.iowq_state(), None);
            let second = IoUring::new(8).unwrap();
            let mut shared_query = [0; 2];
            second
                .submitter()
                .register_iowq_max_workers(&mut shared_query)
                .unwrap();
            assert_eq!(shared_query, query);

            let sqe = opcode::Nop::new()
                .build()
                .flags(io_uring::squeue::Flags::ASYNC);
            for _ in 0..8 {
                // SAFETY: NOP has no borrowed resources; SQ has eight entries.
                unsafe { ring.submission().push(&sqe) }.unwrap();
            }
            loop {
                match ring.submit_and_wait(8) {
                    Err(error) if error.raw_os_error() == Some(libc::EINTR) => continue,
                    result => {
                        result.unwrap();
                        break;
                    }
                }
            }
            assert_eq!(
                ring.completion()
                    .map(|cqe| cqe.result())
                    .collect::<Vec<_>>(),
                vec![0; 8]
            );
            let workers = observation::worker_masks().unwrap();
            for allowed in &workers {
                assert_eq!(allowed, &cpu.to_string());
            }
            assert!(
                (1..=4).contains(&workers.len()),
                "bounded worker masks: {workers:?}"
            );
        })
        .join()
        .unwrap();
    }
}
