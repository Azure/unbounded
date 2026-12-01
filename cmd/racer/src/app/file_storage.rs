//! Startup-only sizing of file-mode slabs from the filesystem that holds them.

use super::devices;
use crate::config::Config;
use crate::error::{Error, Result};
use crate::model::WorkerId;
use crate::store::layout::{self, Facts, Reason};
use page_alloc::Alignment;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// File-mode storage sizes, from settings where set and the filesystem otherwise.
#[derive(Debug, PartialEq, Eq)]
pub struct Sizes {
    pub slab_bytes: u64,
    pub segment_bytes: u64,
    /// Page-index entries per worker.
    pub page_entries: usize,
    pub checkpoint_bytes: usize,
}

/// Size the slab files of `workers`, logging the chosen layout.
pub(super) fn size(config: &Config, workers: &[WorkerId]) -> Result<Sizes> {
    let (slab_bytes, segment_bytes) = match config.slab_bytes {
        Some(slab) => {
            let segment = config
                .segment_bytes
                .unwrap_or_else(|| layout::segment_for(slab));
            eprintln!(
                "racer: slab layout slab_bytes_per_worker={slab} segment_bytes={segment} reason=configured"
            );
            (slab, segment)
        }
        None => {
            let facts = probe(config, workers).map_err(|error| {
                eprintln!(
                    "racer: cannot size slabs in {}: {error}",
                    config.slab_directory.display()
                );
                Error::Os(error.raw_os_error().unwrap_or(libc::EIO))
            })?;
            let layout = layout::layout(&facts);
            eprintln!(
                "racer: slab layout filesystem_bytes={} available_bytes={} own_bytes={} dedicated={} budget_bytes={} workers={} slab_bytes_per_worker={} segment_bytes={} reason={}",
                facts.size,
                facts.available,
                facts.own,
                facts.dedicated,
                layout.budget,
                facts.workers,
                layout.slab_bytes,
                layout.segment_bytes,
                layout.reason.as_str(),
            );
            if layout.reason == Reason::Minimum {
                eprintln!(
                    "racer: slab budget of {} bytes is below the smallest usable slab; using {} bytes per worker, which can fill the filesystem",
                    layout.budget, layout.slab_bytes
                );
            }
            (layout.slab_bytes, layout.segment_bytes)
        }
    };
    derived(config, workers.len(), slab_bytes, segment_bytes)
}

/// Fill in page-index and checkpoint budgets as device mode does.
fn derived(config: &Config, workers: usize, slab_bytes: u64, segment_bytes: u64) -> Result<Sizes> {
    if workers == 0 || segment_bytes == 0 || !slab_bytes.is_multiple_of(segment_bytes) {
        return Err(Error::InvalidConfiguration);
    }
    let segments = slab_bytes / segment_bytes;
    // File-mode records are aligned to the direct I/O unit, at most 4 KiB.
    let record = devices::page_record_bytes(Alignment::new(4096, 4096, 4096)?)?;
    let page_entries = match config.disk_page_entries {
        Some(entries) => (entries.get() / workers).max(1),
        None => devices::page_entries(config, 0, workers, segments, segment_bytes, record),
    };
    let checkpoint_bytes = match config.checkpoint_bytes {
        Some(bytes) => bytes.get(),
        None => devices::checkpoint_bytes(
            config,
            devices::snapshot_bytes(config, workers, segments, page_entries),
        ),
    };
    Ok(Sizes {
        slab_bytes,
        segment_bytes,
        page_entries,
        checkpoint_bytes,
    })
}

fn probe(config: &Config, workers: &[WorkerId]) -> io::Result<Facts> {
    let directory = &config.slab_directory;
    // Slab startup creates the directory; until then its nearest existing
    // ancestor is on the filesystem it will be created on.
    let parent = directory
        .ancestors()
        .find(|path| path.is_dir())
        .unwrap_or(Path::new("."));
    let (size, available) = statvfs(parent)?;
    let mut own = 0u64;
    let mut sizes = Vec::with_capacity(workers.len());
    for worker in workers {
        let path = directory.join(format!("worker-{}-slab-0.dat", worker.0));
        if let Ok(metadata) = std::fs::symlink_metadata(path)
            && metadata.is_file()
        {
            own = own.saturating_add(metadata.blocks().saturating_mul(512));
            sizes.push(metadata.len());
        }
    }
    let existing = sizes
        .first()
        .copied()
        .filter(|&first| sizes.len() == workers.len() && sizes.iter().all(|&s| s == first));
    let dedicated = std::fs::canonicalize(directory)
        .ok()
        .zip(std::fs::read_to_string("/proc/self/mountinfo").ok())
        .is_some_and(|(directory, mountinfo)| layout::dedicated(&mountinfo, &directory));
    Ok(Facts {
        size,
        available,
        own,
        dedicated,
        existing,
        workers: workers.len() as u64,
        percent: config.disk_percent,
        segment: config.segment_bytes,
        reserve: config.free_segment_reserve as u64,
    })
}

/// Size and unprivileged available bytes of the filesystem holding `path`.
fn statvfs(path: &Path) -> io::Result<(u64, u64)> {
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: statvfs is plain old data; the kernel fills it on success.
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: valid C path and writable statvfs storage for this call.
    if unsafe { libc::statvfs(path.as_ptr(), &mut stat) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let unit = stat.f_frsize as u64;
    Ok((
        (stat.f_blocks as u64).saturating_mul(unit),
        (stat.f_bavail as u64).saturating_mul(unit),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroUsize;

    const MIB: u64 = 1024 * 1024;

    fn scratch(name: &str) -> std::path::PathBuf {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("file-storage-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn configured_sizes_are_used_as_is() {
        let mut c = crate::test_support::cluster::config(false);
        c.slab_bytes = Some(1024 * MIB);
        c.segment_bytes = Some(64 * MIB);
        c.disk_page_entries = NonZeroUsize::new(8192);
        c.checkpoint_bytes = NonZeroUsize::new(32 * MIB as usize);
        let workers = [WorkerId(0), WorkerId(1)];
        assert_eq!(
            size(&c, &workers).unwrap(),
            Sizes {
                slab_bytes: 1024 * MIB,
                segment_bytes: 64 * MIB,
                page_entries: 4096,
                checkpoint_bytes: 32 * MIB as usize,
            }
        );
        // An unset segment follows the slab size.
        c.segment_bytes = None;
        c.slab_bytes = Some(4096 * MIB);
        assert_eq!(size(&c, &workers).unwrap().segment_bytes, 256 * MIB);
        assert!(derived(&c, 0, 4096 * MIB, 256 * MIB).is_err());
        assert!(derived(&c, 1, 4096 * MIB, 0).is_err());
        assert!(derived(&c, 1, 4096 * MIB + 1, 256 * MIB).is_err());
    }

    #[test]
    fn unset_budgets_are_derived_like_device_mode() {
        let mut c = crate::test_support::cluster::config(false);
        c.disk_page_entries = None;
        c.checkpoint_bytes = None;
        // 600 x 1 GiB segments, 598 after the reserve, 63 full records each.
        let sizes = derived(&c, 2, 600 * 1024 * MIB, 1024 * MIB).unwrap();
        assert_eq!(sizes.page_entries, 598 * 63);
        assert_eq!(
            sizes.checkpoint_bytes,
            devices::checkpoint_bytes(&c, devices::snapshot_bytes(&c, 2, 600, 598 * 63))
        );
        // Small slabs keep the 65536 node-wide page-index floor and 64 MiB checkpoint floor.
        let small = derived(&c, 2, 192 * MIB, 64 * MIB).unwrap();
        assert_eq!(small.page_entries, 32768);
        assert!(small.checkpoint_bytes >= 64 * MIB as usize);
        // A huge cache is capped at 1,000,000 entries per worker and a 4 GiB checkpoint.
        let huge = derived(&c, 1, 1_000_000 * 1024 * MIB, 1024 * MIB).unwrap();
        assert_eq!(huge.page_entries, 1_000_000);
        assert!(huge.checkpoint_bytes > sizes.checkpoint_bytes);
        assert!(huge.checkpoint_bytes <= 4096 * MIB as usize);
    }

    #[test]
    fn filesystem_probe_sees_existing_slabs() {
        let directory = scratch("probe");
        let mut c = crate::test_support::cluster::config(false);
        c.slab_directory = directory.join("slabs");
        c.slab_bytes = None;
        c.segment_bytes = None;
        c.disk_percent = Some(1);
        let workers = [WorkerId(0), WorkerId(1)];
        // A missing directory is sized from its parent's filesystem.
        let facts = probe(&c, &workers).unwrap();
        assert!(facts.size > 0 && facts.available <= facts.size);
        assert_eq!(
            (facts.own, facts.existing, facts.dedicated),
            (0, None, false)
        );
        assert_eq!(facts.percent, Some(1));
        std::fs::create_dir_all(&c.slab_directory).unwrap();
        let file = |worker: u32, bytes: u64| {
            let file =
                std::fs::File::create(c.slab_directory.join(format!("worker-{worker}-slab-0.dat")))
                    .unwrap();
            file.set_len(bytes).unwrap();
            std::os::unix::fs::FileExt::write_all_at(&file, &[1; 4096], 0).unwrap();
        };
        file(0, 192 * MIB);
        assert_eq!(probe(&c, &workers).unwrap().existing, None);
        file(1, 256 * MIB);
        let facts = probe(&c, &workers).unwrap();
        assert_eq!(facts.existing, None);
        assert!(facts.own >= 2 * 4096 && facts.own < 192 * MIB);
        file(1, 192 * MIB);
        assert_eq!(probe(&c, &workers).unwrap().existing, Some(192 * MIB));
        let sizes = size(&c, &workers).unwrap();
        assert_eq!(sizes.slab_bytes % sizes.segment_bytes, 0);
        std::fs::remove_dir_all(&directory).unwrap();
    }
}
