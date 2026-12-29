//! File-mode slab sizing: a pure policy over facts about the slab filesystem.

use std::path::Path;

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;

/// Fewest segments a sized slab holds, when the free reserve allows.
pub const MIN_SEGMENTS: u64 = 3;

/// Most segments one slab may hold; the allocator's configuration limit.
pub use page_alloc::MAX_SEGMENTS;

/// The segment size for a slab of `slab_bytes` per worker. Larger segments
/// waste less of each segment after whole 16 MiB pages, but need more space.
pub fn segment_for(slab_bytes: u64) -> u64 {
    if slab_bytes >= 32 * GIB {
        GIB
    } else if slab_bytes >= 2 * GIB {
        256 * MIB
    } else {
        64 * MIB
    }
}

/// What startup knows about the slab filesystem and existing slab files.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Facts {
    /// Filesystem size in bytes.
    pub size: u64,
    /// Bytes available to unprivileged writers.
    pub available: u64,
    /// Bytes allocated to this node's current slab files.
    pub own: u64,
    /// The slab directory is the root of a filesystem mounted there.
    pub dedicated: bool,
    /// The size every current worker's slab file shares, when all exist.
    pub existing: Option<u64>,
    pub workers: u64,
    /// `RACER_DISK_PERCENT`.
    pub percent: Option<u64>,
    /// `RACER_SEGMENT_BYTES`.
    pub segment: Option<u64>,
    /// `RACER_FREE_SEGMENT_RESERVE_PER_WORKER`.
    pub reserve: u64,
}

/// Why a layout has its size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    /// Sized from the automatic filesystem budget.
    Derived,
    /// Sized from `RACER_DISK_PERCENT`.
    Override,
    /// The existing slab size, kept to avoid a cold start.
    Sticky,
    /// The budget is below the smallest usable slab.
    Minimum,
}

impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Derived => "derived",
            Self::Override => "override",
            Self::Sticky => "sticky",
            Self::Minimum => "minimum",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    /// Bytes all slabs may use together.
    pub budget: u64,
    pub slab_bytes: u64,
    pub segment_bytes: u64,
    pub reason: Reason,
}

/// Size each worker's slab from `facts`.
///
/// Space the slabs already hold counts as free, so a restart sees the same
/// budget. A shared filesystem, such as the node root, stays at most 75% used,
/// below the kubelet's default image garbage collection (85%) and eviction
/// (90%) thresholds.
pub fn layout(facts: &Facts) -> Layout {
    let percent = |p: u64| (u128::from(facts.size) * u128::from(p) / 100) as u64;
    let others = facts
        .size
        .saturating_sub(facts.available)
        .saturating_sub(facts.own);
    let budget = match facts.percent {
        Some(p) => percent(p).min(percent(95).saturating_sub(others)),
        None if facts.dedicated => percent(95).saturating_sub(others),
        None => percent(50).min(percent(75).saturating_sub(others)),
    };
    let workers = facts.workers.max(1);
    let minimum = MIN_SEGMENTS.max(facts.reserve + 1);
    let segment = |slab: u64| facts.segment.unwrap_or_else(|| segment_for(slab));
    let fits = |slab: u64| {
        let segments = slab / segment(slab);
        slab.is_multiple_of(segment(slab)) && (minimum..=MAX_SEGMENTS).contains(&segments)
    };
    let raw = budget / workers;
    let slab = (raw / segment(raw)).min(MAX_SEGMENTS) * segment(raw);
    // Other files come and go; keep a fitting slab unless it would grow by a
    // quarter or overshoot the budget by more than 5% of the filesystem, since
    // any size change starts that worker's cache cold.
    if let Some(existing) = facts.existing
        && fits(existing)
        && existing.saturating_mul(workers) <= budget.saturating_add(percent(5))
        && u128::from(slab) * 4 < u128::from(existing) * 5
    {
        return Layout {
            budget,
            slab_bytes: existing,
            segment_bytes: segment(existing),
            reason: Reason::Sticky,
        };
    }
    if slab / segment(raw) < minimum {
        let segment = segment(0);
        return Layout {
            budget,
            slab_bytes: minimum * segment,
            segment_bytes: segment,
            reason: Reason::Minimum,
        };
    }
    Layout {
        budget,
        slab_bytes: slab,
        segment_bytes: segment(raw),
        reason: if facts.percent.is_some() {
            Reason::Override
        } else {
            Reason::Derived
        },
    }
}

/// Whether `/proc/self/mountinfo` text shows a filesystem's root mounted at
/// `directory` itself, as when an administrator dedicates a filesystem to the
/// slab hostPath. A directory on a larger filesystem, even when bind mounted
/// into the container, has a deeper root.
pub fn dedicated(mountinfo: &str, directory: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let directory = directory.as_os_str().as_bytes();
    let mut found = false;
    for line in mountinfo.lines() {
        let mut fields = line.split(' ');
        let (Some(root), Some(point)) = (fields.nth(3), fields.next()) else {
            continue;
        };
        // Later entries are mounted over earlier ones at the same point.
        if unescape(point) == directory {
            found = root == "/";
        }
    }
    found
}

/// Undo the kernel's octal escapes (`\040` for space) in a mountinfo path.
fn unescape(field: &str) -> Vec<u8> {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && let Some(octal) = bytes.get(i + 1..i + 4)
            && octal.iter().all(|b| (b'0'..=b'7').contains(b))
            && let Ok(code) = u8::from_str_radix(std::str::from_utf8(octal).unwrap_or(""), 8)
        {
            out.push(code);
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shared(size: u64, available: u64, workers: u64) -> Facts {
        Facts {
            size,
            available,
            workers,
            reserve: 2,
            ..Facts::default()
        }
    }

    #[test]
    fn segment_ladder_steps_at_two_and_thirty_two_gib() {
        assert_eq!(segment_for(0), 64 * MIB);
        assert_eq!(segment_for(2 * GIB - 1), 64 * MIB);
        assert_eq!(segment_for(2 * GIB), 256 * MIB);
        assert_eq!(segment_for(32 * GIB - 1), 256 * MIB);
        assert_eq!(segment_for(32 * GIB), GIB);
    }

    #[test]
    fn shared_filesystem_takes_half_while_staying_below_three_quarters() {
        // 20 GiB used by others: half (50 GiB) still leaves it 70% used.
        let l = layout(&shared(100 * GIB, 80 * GIB, 4));
        assert_eq!(l.budget, 50 * GIB);
        assert_eq!(l.slab_bytes, 12 * GIB + 512 * MIB);
        assert_eq!(l.segment_bytes, 256 * MIB);
        assert_eq!(l.reason, Reason::Derived);
        // 60 GiB used by others: only 15 GiB keeps it at 75%.
        let l = layout(&shared(100 * GIB, 40 * GIB, 1));
        assert_eq!(l.budget, 15 * GIB);
        assert_eq!(l.slab_bytes, 15 * GIB);
    }

    #[test]
    fn own_slabs_count_as_free_space() {
        let mut f = shared(100 * GIB, 30 * GIB, 4);
        f.own = 50 * GIB;
        assert_eq!(layout(&f).budget, 50 * GIB);
    }

    #[test]
    fn dedicated_filesystem_fills_to_ninety_five_percent() {
        let mut f = shared(1000 * GIB, 1000 * GIB, 8);
        f.dedicated = true;
        let l = layout(&f);
        assert_eq!(l.budget, 950 * GIB);
        assert_eq!(l.slab_bytes, 118 * GIB);
        assert_eq!(l.segment_bytes, GIB);
        f.available = 900 * GIB;
        assert_eq!(layout(&f).budget, 850 * GIB);
    }

    #[test]
    fn percent_override_is_capped_at_ninety_five_percent_used() {
        let mut f = shared(100 * GIB, 80 * GIB, 1);
        f.percent = Some(30);
        let l = layout(&f);
        assert_eq!((l.budget, l.reason), (30 * GIB, Reason::Override));
        f.percent = Some(90);
        assert_eq!(layout(&f).budget, 75 * GIB);
        f.dedicated = true;
        f.percent = Some(10);
        assert_eq!(layout(&f).budget, 10 * GIB);
    }

    #[test]
    fn full_filesystem_gets_the_minimum_slab() {
        let l = layout(&shared(100 * GIB, 10 * GIB, 4));
        assert_eq!(l.budget, 0);
        assert_eq!(l.slab_bytes, 3 * 64 * MIB);
        assert_eq!(l.segment_bytes, 64 * MIB);
        assert_eq!(l.reason, Reason::Minimum);
        // An empty statvfs result is no better.
        assert_eq!(layout(&shared(0, 0, 1)).reason, Reason::Minimum);
        // A larger reserve raises the minimum.
        let mut f = shared(0, 0, 1);
        f.reserve = 5;
        assert_eq!(layout(&f).slab_bytes, 6 * 64 * MIB);
        f.segment = Some(GIB);
        assert_eq!(layout(&f).slab_bytes, 6 * GIB);
    }

    #[test]
    fn existing_slab_is_kept_while_it_fits_and_growth_is_small() {
        let mut f = shared(100 * GIB, 80 * GIB, 4);
        f.existing = Some(12 * GIB);
        let l = layout(&f);
        assert_eq!(l.slab_bytes, 12 * GIB);
        assert_eq!(l.segment_bytes, 256 * MIB);
        assert_eq!(l.reason, Reason::Sticky);
        // Grows by a quarter or more: resize.
        f.existing = Some(10 * GIB);
        assert_eq!(layout(&f).slab_bytes, 12 * GIB + 512 * MIB);
        assert_eq!(layout(&f).reason, Reason::Derived);
        // Over budget by less than 5% of the filesystem: keep.
        f.existing = Some(13 * GIB);
        assert_eq!(layout(&f).reason, Reason::Sticky);
        // Over budget by more: shrink.
        f.existing = Some(14 * GIB);
        assert_eq!(layout(&f).slab_bytes, 12 * GIB + 512 * MIB);
        // Not a whole number of its own segments: resize.
        f.existing = Some(12 * GIB + 64 * MIB);
        assert_eq!(layout(&f).reason, Reason::Derived);
        // Too few segments: resize.
        f.existing = Some(128 * MIB);
        assert_eq!(layout(&f).reason, Reason::Derived);
        // A slightly smaller existing slab survives.
        let mut f = shared(100 * GIB, 40 * GIB, 1);
        f.existing = Some(13 * GIB);
        assert_eq!(layout(&f).slab_bytes, 13 * GIB);
    }

    #[test]
    fn explicit_segment_and_segment_cap_apply() {
        let mut f = shared(100 * GIB, 80 * GIB, 4);
        f.segment = Some(GIB);
        let l = layout(&f);
        assert_eq!((l.slab_bytes, l.segment_bytes), (12 * GIB, GIB));
        let mut f = shared(u64::MAX, u64::MAX, 1);
        f.dedicated = true;
        f.segment = Some(64 * MIB);
        assert_eq!(layout(&f).slab_bytes, MAX_SEGMENTS * 64 * MIB);
        // A layout never sizes a slab that the allocator rejects.
        for segment in [None, Some(64 * MIB), Some(256 * MIB), Some(GIB)] {
            f.segment = segment;
            let l = layout(&f);
            assert!(l.slab_bytes / l.segment_bytes <= page_alloc::MAX_SEGMENTS);
        }
        // Zero workers behave as one.
        assert_eq!(
            layout(&shared(100 * GIB, 100 * GIB, 0)).slab_bytes,
            50 * GIB
        );
    }

    #[test]
    fn mountinfo_detects_a_filesystem_root_at_the_directory() {
        let slabs = Path::new("/var/lib/racer/slabs");
        let root = "22 1 8:1 / / rw,relatime - ext4 /dev/sda1 rw\n";
        let bind = "30 22 8:1 /var/lib/racer/slabs /var/lib/racer/slabs rw - ext4 /dev/sda1 rw\n";
        let own = "31 22 8:16 / /var/lib/racer/slabs rw - xfs /dev/sdb rw\n";
        let parent = "32 22 8:16 / /var/lib/racer rw - xfs /dev/sdb rw\n";
        assert!(!dedicated(root, slabs));
        assert!(!dedicated(&format!("{root}{bind}"), slabs));
        assert!(dedicated(&format!("{root}{own}"), slabs));
        assert!(!dedicated(&format!("{root}{parent}"), slabs));
        // The last mount at a point is the visible one.
        assert!(!dedicated(&format!("{own}{bind}"), slabs));
        assert!(dedicated(&format!("{bind}{own}"), slabs));
        // Escaped paths and malformed lines.
        let spaced = "33 22 8:16 / /mnt/racer\\040slabs rw - xfs /dev/sdb rw\n";
        assert!(dedicated(spaced, Path::new("/mnt/racer slabs")));
        assert!(!dedicated("garbage\n\n1 2 3\n", slabs));
        assert_eq!(unescape("a\\0b\\134c\\+12\\"), b"a\\0b\\c\\+12\\");
    }
}
