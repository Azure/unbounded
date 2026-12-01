//! Kernel io_uring backend.
use super::op::Op;
use crate::{Error, Result};
use io_uring::{IoUring, cqueue, types};
use std::{os::fd::AsRawFd, time::Duration};

// Linux UAPI setup flags.
const SETUP_CQSIZE: u32 = 1 << 3;
const SETUP_SUBMIT_ALL: u32 = 1 << 7;
const SETUP_COOP_TASKRUN: u32 = 1 << 8;
const SETUP_TASKRUN_FLAG: u32 = 1 << 9;
const SETUP_SINGLE_ISSUER: u32 = 1 << 12;
const SETUP_NORMAL: u32 = SETUP_CQSIZE | SETUP_SUBMIT_ALL | SETUP_SINGLE_ISSUER;
const SETUP_COOPERATIVE: u32 = SETUP_NORMAL | SETUP_COOP_TASKRUN | SETUP_TASKRUN_FLAG;

/// Counters for kernel entries, used to verify the skip-empty-enter contract.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct EnterStats {
    /// `io_uring_enter` calls that submitted SQEs without waiting.
    pub submits: u64,

    /// `io_uring_enter` calls that waited for a completion.
    pub waits: u64,

    /// Submission requests skipped because the SQ was empty.
    pub skipped: u64,

    /// SQEs queued with `IOSQE_ASYNC`.
    pub offloaded: u64,
}

/// Largest SQ the kernel accepts without `IORING_SETUP_CLAMP`
/// (`IORING_MAX_ENTRIES` in `include/uapi/linux/io_uring.h`).
pub(crate) const MAX_SQ_ENTRIES: u32 = 32768;

/// Largest CQ the kernel accepts without `IORING_SETUP_CLAMP`
/// (`IORING_MAX_CQ_ENTRIES`), twice [`MAX_SQ_ENTRIES`].
pub(crate) const MAX_CQ_ENTRIES: u32 = 2 * MAX_SQ_ENTRIES;

/// Clamp a requested SQ size to the kernel maximum. The CQ is sized at twice
/// this value, so it stays at or below [`MAX_CQ_ENTRIES`].
fn clamped_sq(requested: u32) -> u32 {
    requested.min(MAX_SQ_ENTRIES)
}

/// The kernel ring and its setup facts.
pub(crate) struct UringDriver {
    ring: IoUring,

    flags: u32,

    ext_arg: bool,

    pub(crate) stats: EnterStats,
}

impl UringDriver {
    /// Build a ring with up to `requested_sq` submission and `2 *
    /// requested_sq` completion entries, preferring `COOP_TASKRUN |
    /// TASKRUN_FLAG` with `SINGLE_ISSUER` and `SUBMIT_ALL`, then falling back
    /// when the kernel rejects setup flags. Cooperative task work avoids
    /// forceful task-work notification IPIs, not device interrupts;
    /// `TASKRUN_FLAG` lets an empty submit drive it.
    ///
    /// The SQ is clamped to [`MAX_SQ_ENTRIES`] and the CQ to
    /// [`MAX_CQ_ENTRIES`], because the kernel rejects larger rings with
    /// `EINVAL` unless `IORING_SETUP_CLAMP` is set. A clamped ring still holds
    /// every admitted operation: a full SQ is flushed before the next push and
    /// the kernel keeps overflowing completions, so the clamp only costs extra
    /// submissions.
    ///
    /// The kernel charges ring memory to `RLIMIT_MEMLOCK` for unprivileged
    /// users, and the limit is shared by every ring the user holds. When
    /// setup fails with `ENOMEM` the ring is halved, down to
    /// [`MIN_FALLBACK_SQ`]: a full SQ is flushed before the next push and
    /// the kernel keeps overflowing completions, so a smaller ring only
    /// costs extra submissions.
    pub(crate) fn new(requested_sq: u32) -> Result<Self> {
        let sq = clamped_sq(requested_sq);
        debug_assert!(sq * 2 <= MAX_CQ_ENTRIES);
        let mut used = 0;
        let ring = shrink_ring(sq, |sq| {
            probe_ring(|flags| {
                used = flags;
                let mut builder = IoUring::builder();
                builder.setup_cqsize(sq * 2);
                if flags & SETUP_SUBMIT_ALL != 0 {
                    builder.setup_submit_all();
                }
                if flags & SETUP_SINGLE_ISSUER != 0 {
                    builder.setup_single_issuer();
                }
                if flags & SETUP_COOP_TASKRUN != 0 {
                    builder.setup_coop_taskrun();
                }
                if flags & SETUP_TASKRUN_FLAG != 0 {
                    builder.setup_taskrun_flag();
                }
                builder.build(sq)
            })
        })
        .map_err(Error::from_io)?;
        let ext_arg = ring.params().is_feature_ext_arg();
        Ok(Self {
            ring,
            flags: used,
            ext_arg,
            stats: EnterStats::default(),
        })
    }

    /// Configure helpers before the fresh ring receives application I/O.
    pub(crate) fn configure_iowq(
        &mut self,
        queue_entries: u32,
        config: &super::IowqConfig,
    ) -> Result<super::IowqState> {
        super::iowq::configure(&mut self.ring, queue_entries, config)
    }

    /// Setup flags the kernel accepted.
    pub(crate) fn setup_flags(&self) -> u32 {
        self.flags
    }

    /// The kernel's actual ring sizes after setup.
    #[cfg(test)]
    pub(crate) fn ring_entries(&self) -> (u32, u32) {
        let params = self.ring.params();
        (params.sq_entries(), params.cq_entries())
    }

    /// Queue one SQE; `Err` when the SQ is full.
    pub(crate) fn push(
        &mut self,
        user_data: u64,
        op: &Op,
        offload: bool,
    ) -> std::result::Result<(), ()> {
        let (sqe, offloaded) = op.issue(offload);
        let sqe = sqe.user_data(user_data);
        // SAFETY: the slot owning every pointer in `op` outlives both CQEs.
        unsafe { self.ring.submission().push(&sqe) }.map_err(|_| ())?;
        self.stats.offloaded += u64::from(offloaded);
        Ok(())
    }

    /// Pop one CQE.
    pub(crate) fn next_cqe(&mut self) -> Option<(u64, i32, u32)> {
        let cqe = self.ring.completion().next()?;
        Some((cqe.user_data(), cqe.result(), cqe.flags()))
    }

    /// Whether completions are waiting in the CQ.
    pub(crate) fn has_cqes(&mut self) -> bool {
        !self.ring.completion().is_empty()
    }

    /// Submit queued SQEs, skipping the syscall when nothing requires it.
    pub(crate) fn submit(&mut self) -> Result<()> {
        if !self.enter_required() {
            self.stats.skipped += 1;
            return Ok(());
        }
        self.stats.submits += 1;
        transient(self.ring.submit())
    }

    /// Submit and wait for at least one completion or until `timeout`.
    pub(crate) fn wait(&mut self, timeout: Option<Duration>) -> Result<()> {
        if self.has_cqes() {
            return self.submit();
        }
        self.stats.waits += 1;
        match timeout {
            None => transient(self.ring.submit_and_wait(1)),
            Some(timeout) if self.ext_arg => {
                let ts = types::Timespec::from(timeout);
                let args = types::SubmitArgs::new().timespec(&ts);
                match self.ring.submitter().submit_with_args(1, &args) {
                    Err(error) if error.raw_os_error() == Some(libc::ETIME) => Ok(()),
                    result => transient(result),
                }
            }
            Some(timeout) => {
                // Without EXT_ARG, submit then ppoll the ring descriptor, which
                // becomes readable when CQEs are posted.
                transient(self.ring.submit())?;
                if self.has_cqes() {
                    return Ok(());
                }
                let mut fds = [libc::pollfd {
                    fd: self.ring.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                }];
                let ts = libc::timespec {
                    tv_sec: timeout.as_secs().min(i64::MAX as u64) as libc::time_t,
                    tv_nsec: timeout.subsec_nanos() as libc::c_long,
                };
                // SAFETY: borrows initialized locals for the call only.
                let result = unsafe { libc::ppoll(fds.as_mut_ptr(), 1, &ts, std::ptr::null()) };
                if result < 0 && std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR)
                {
                    return Err(Error::last_os_error());
                }
                Ok(())
            }
        }
    }

    /// Whether `io_uring_enter` is needed: queued SQEs, CQ overflow, or task
    /// work. Unknown setup modes stay fail-closed.
    fn enter_required(&mut self) -> bool {
        let sq = self.ring.submission();
        submission_required(self.flags, sq.is_empty(), sq.cq_overflow(), sq.taskrun())
    }
}

/// Whether a multishot CQE will be followed by more.
pub(crate) fn more(flags: u32) -> bool {
    cqueue::more(flags)
}

/// Probe setup combinations, keeping the first ring the kernel accepts.
fn probe_ring<T>(mut build: impl FnMut(u32) -> std::io::Result<T>) -> std::io::Result<T> {
    for flags in [
        SETUP_COOPERATIVE,
        SETUP_NORMAL,
        SETUP_CQSIZE | SETUP_SUBMIT_ALL,
        SETUP_CQSIZE,
    ] {
        match build(flags) {
            Err(error) if error.raw_os_error() == Some(libc::EINVAL) && flags != SETUP_CQSIZE => (),
            result => return result,
        }
    }
    unreachable!("the baseline setup returns its result")
}

/// Smallest SQ [`shrink_ring`] falls back to under memory pressure.
pub(crate) const MIN_FALLBACK_SQ: u32 = 64;

/// Build with `sq` entries, halving on `ENOMEM` until it succeeds, fails
/// otherwise, or reaches [`MIN_FALLBACK_SQ`] (or `sq`, if smaller).
fn shrink_ring<T>(
    mut sq: u32,
    mut build: impl FnMut(u32) -> std::io::Result<T>,
) -> std::io::Result<T> {
    let floor = sq.min(MIN_FALLBACK_SQ);
    loop {
        match build(sq) {
            Err(error) if error.raw_os_error() == Some(libc::ENOMEM) && sq > floor => {
                sq = (sq / 2).max(floor);
            }
            result => return result,
        }
    }
}

/// Skip empty submissions only for known modes without pending kernel work.
/// `DEFER_TASKRUN` remains unsupported: it needs an explicit GETEVENTS policy,
/// not just a broader setup mask. Unknown modes conservatively require entry.
fn submission_required(setup_flags: u32, empty: bool, cq_overflow: bool, taskrun: bool) -> bool {
    setup_flags & !SETUP_COOPERATIVE != 0 || !empty || cq_overflow || taskrun
}

/// Defer transient enter failures to the next turn; report fatal ones.
fn transient(result: std::io::Result<usize>) -> Result<()> {
    match result {
        Ok(_) => Ok(()),
        Err(error)
            if matches!(
                error.raw_os_error(),
                Some(libc::EINTR | libc::EAGAIN | libc::EBUSY | libc::ETIME)
            ) =>
        {
            Ok(())
        }
        Err(error) => Err(Error::from_io(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probing_falls_back_only_on_einval() {
        let mut tried = Vec::new();
        let result = probe_ring(|flags| {
            tried.push(flags);
            if flags == SETUP_CQSIZE {
                Ok(flags)
            } else {
                Err(std::io::Error::from_raw_os_error(libc::EINVAL))
            }
        });
        assert_eq!(result.unwrap(), SETUP_CQSIZE);
        assert_eq!(
            tried,
            [
                SETUP_COOPERATIVE,
                SETUP_NORMAL,
                SETUP_CQSIZE | SETUP_SUBMIT_ALL,
                SETUP_CQSIZE,
            ]
        );

        // A non-EINVAL failure at any tier must be returned without trying
        // another setup mode. ENOMEM is handled by the outer shrink loop.
        for fail_at in 0..4 {
            for errno in [libc::ENOMEM, libc::EPERM, libc::ENOSYS, libc::EBUSY] {
                let mut attempts = 0;
                let result: std::io::Result<()> = probe_ring(|_| {
                    let error = if attempts == fail_at {
                        errno
                    } else {
                        libc::EINVAL
                    };
                    attempts += 1;
                    Err(std::io::Error::from_raw_os_error(error))
                });
                assert_eq!(result.unwrap_err().raw_os_error(), Some(errno));
                assert_eq!(attempts, fail_at + 1);
            }
        }
    }

    #[test]
    fn probing_keeps_the_first_supported_mode() {
        let modes = [
            SETUP_COOPERATIVE,
            SETUP_NORMAL,
            SETUP_CQSIZE | SETUP_SUBMIT_ALL,
            SETUP_CQSIZE,
        ];
        for (index, accepted) in modes.iter().copied().enumerate() {
            let mut tried = Vec::new();
            let result = probe_ring(|flags| {
                tried.push(flags);
                if flags == accepted {
                    Ok(flags)
                } else {
                    Err(std::io::Error::from_raw_os_error(libc::EINVAL))
                }
            });
            assert_eq!(result.unwrap(), accepted);
            assert_eq!(tried, modes[..=index]);
        }
    }

    #[test]
    fn probing_returns_the_baseline_error() {
        let mut attempts = 0;
        let result: std::io::Result<()> = probe_ring(|_| {
            attempts += 1;
            Err(std::io::Error::from_raw_os_error(libc::EINVAL))
        });
        assert_eq!(result.unwrap_err().raw_os_error(), Some(libc::EINVAL));
        assert_eq!(attempts, 4);
    }

    #[test]
    fn requested_sq_is_clamped_to_the_kernel_maximum() {
        assert_eq!(MAX_SQ_ENTRIES, 32768);
        assert_eq!(MAX_CQ_ENTRIES, 65536);
        for requested in [1, MAX_SQ_ENTRIES / 2, MAX_SQ_ENTRIES] {
            assert_eq!(clamped_sq(requested), requested);
            assert!(clamped_sq(requested) * 2 <= MAX_CQ_ENTRIES);
        }
        for requested in [MAX_SQ_ENTRIES + 1, 2 * MAX_SQ_ENTRIES, u32::MAX] {
            assert_eq!(clamped_sq(requested), MAX_SQ_ENTRIES);
            assert_eq!(clamped_sq(requested) * 2, MAX_CQ_ENTRIES);
        }
    }

    #[test]
    fn ring_shrinks_only_on_enomem() {
        let enomem = || std::io::Error::from_raw_os_error(libc::ENOMEM);
        let mut tried = Vec::new();
        let result = shrink_ring(1024, |sq| {
            tried.push(sq);
            if sq <= 256 { Ok(sq) } else { Err(enomem()) }
        });
        assert_eq!(result.unwrap(), 256);
        assert_eq!(tried, [1024, 512, 256]);

        // Stops at the floor and reports the last error.
        tried.clear();
        let result: std::io::Result<u32> = shrink_ring(300, |sq| {
            tried.push(sq);
            Err(enomem())
        });
        assert_eq!(result.unwrap_err().raw_os_error(), Some(libc::ENOMEM));
        assert_eq!(tried, [300, 150, 75, 64]);

        // A ring already below the floor is tried once.
        tried.clear();
        let result: std::io::Result<u32> = shrink_ring(8, |sq| {
            tried.push(sq);
            Err(enomem())
        });
        assert!(result.is_err());
        assert_eq!(tried, [8]);

        // Other errors are not retried.
        tried.clear();
        let result: std::io::Result<u32> = shrink_ring(1024, |sq| {
            tried.push(sq);
            Err(std::io::Error::from_raw_os_error(libc::EPERM))
        });
        assert_eq!(result.unwrap_err().raw_os_error(), Some(libc::EPERM));
        assert_eq!(tried, [1024]);
    }

    #[test]
    fn empty_submission_is_skipped_only_in_known_modes() {
        for flags in [
            SETUP_COOPERATIVE,
            SETUP_NORMAL,
            SETUP_CQSIZE | SETUP_SUBMIT_ALL,
            SETUP_CQSIZE,
        ] {
            for empty in [true, false] {
                for cq_overflow in [true, false] {
                    for taskrun in [true, false] {
                        assert_eq!(
                            submission_required(flags, empty, cq_overflow, taskrun),
                            !empty || cq_overflow || taskrun,
                            "flags={flags:#x}, empty={empty}, overflow={cq_overflow}, taskrun={taskrun}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn defer_taskrun_and_unknown_modes_always_require_entry() {
        const SETUP_DEFER_TASKRUN: u32 = 1 << 13;
        for unsupported in [1, 1 << 1, SETUP_DEFER_TASKRUN, 1 << 31] {
            for flags in [
                unsupported,
                SETUP_NORMAL | unsupported,
                SETUP_COOPERATIVE | unsupported,
            ] {
                assert!(submission_required(flags, true, false, false));
                assert!(submission_required(flags, false, false, false));
                assert!(submission_required(flags, true, true, false));
                assert!(submission_required(flags, true, false, true));
            }
        }
    }

    #[test]
    fn transient_errors_are_deferred() {
        for errno in [libc::EINTR, libc::EAGAIN, libc::EBUSY, libc::ETIME] {
            assert_eq!(
                transient(Err(std::io::Error::from_raw_os_error(errno))),
                Ok(())
            );
        }
        assert_eq!(
            transient(Err(std::io::Error::from_raw_os_error(libc::EBADF))),
            Err(Error::Os(libc::EBADF))
        );
    }
}
