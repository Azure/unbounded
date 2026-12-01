//! Fit defaulted budgets to the node's memory and file descriptor limits.
//!
//! Per-worker defaults are multiplied by the planned I/O worker count
//! ([`crate::config::Config::scale_limits`]). That total can exceed what the
//! node or its cgroup holds, so [`fit`] lowers the byte budgets the
//! environment left unset until they fit a memory cap, and the connection
//! ceilings it left unset until their descriptors fit `RLIMIT_NOFILE`. Neither
//! goes below the per-worker floors worker sizing requires, and neither ever
//! raises a budget or touches an explicitly configured one.

use crate::config::{Limits, ScaledLimits};
use crate::error::{Error, Result};
use std::fs;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};

/// v1 reports "no limit" as a page-rounded `i64::MAX`; anything this large is none.
const V1_UNLIMITED: u64 = 1 << 60;

/// Memory facts the cap is computed from. Every field may be unknown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemoryFacts {
    /// Tightest cgroup memory limit across the process's cgroup and its ancestors.
    pub cgroup_limit: Option<u64>,
    /// `MemTotal` from `/proc/meminfo`, in bytes.
    pub mem_total: Option<u64>,
}

impl MemoryFacts {
    /// Read the live cgroup hierarchy and `/proc/meminfo`. Unreadable files
    /// leave a fact unknown; this never fails.
    pub fn read() -> Self {
        let read = |path: &Path| fs::read_to_string(path).ok();
        let memberships = read(Path::new("/proc/self/cgroup")).unwrap_or_default();
        let mounts = read(Path::new("/proc/self/mountinfo")).unwrap_or_default();
        let cgroup_limit = crate::affinity::memory_cgroup_paths(&memberships, &mounts)
            .into_iter()
            .filter_map(|(leaf, root, v2)| {
                let chain = leaf
                    .ancestors()
                    .take_while(|path| path.starts_with(&root))
                    .map(Path::to_path_buf)
                    .collect::<Vec<_>>();
                tightest_limit(&chain, v2, read).map(|(limit, _)| limit)
            })
            .min();
        Self {
            cgroup_limit,
            mem_total: read(Path::new("/proc/meminfo")).and_then(|text| parse_mem_total(&text)),
        }
    }
}

/// Smallest memory limit set on any of `chain`, with the directory that sets
/// it. v2 reads `memory.max` and `memory.high` (`max` is none); v1 reads
/// `memory.limit_in_bytes` (huge values are none). Unreadable or malformed
/// files are ignored.
pub(crate) fn tightest_limit(
    chain: &[PathBuf],
    v2: bool,
    read: impl Fn(&Path) -> Option<String>,
) -> Option<(u64, PathBuf)> {
    let names: &[&str] = if v2 {
        &["memory.max", "memory.high"]
    } else {
        &["memory.limit_in_bytes"]
    };
    chain
        .iter()
        .flat_map(|directory| names.iter().map(move |name| (directory, name)))
        .filter_map(|(directory, name)| {
            let text = read(&directory.join(name))?;
            let limit = if v2 {
                crate::pressure::parse_limit(&text).ok()??
            } else {
                text.trim().parse::<u64>().ok()?
            };
            (limit < V1_UNLIMITED).then(|| (limit, directory.clone()))
        })
        .min_by_key(|(limit, _)| *limit)
}

/// `MemTotal` in bytes from `/proc/meminfo` text.
pub(crate) fn parse_mem_total(text: &str) -> Option<u64> {
    let line = text.lines().find(|line| line.starts_with("MemTotal:"))?;
    let mut fields = line["MemTotal:".len()..].split_whitespace();
    let kib: u64 = fields.next()?.parse().ok()?;
    (fields.next() == Some("kB")).then_some(())?;
    kib.checked_mul(1024)
}

/// Where the memory cap came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapSource {
    /// Half of the tightest cgroup limit.
    Cgroup,
    /// A quarter of `MemTotal`, when no cgroup limit applies.
    MemTotal,
    /// Neither is known; defaults are used as they are.
    Unknown,
}

impl CapSource {
    pub fn name(self) -> &'static str {
        match self {
            Self::Cgroup => "cgroup",
            Self::MemTotal => "mem_total",
            Self::Unknown => "unknown",
        }
    }
}

/// Ceiling on the sum of defaulted host byte budgets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryCap {
    pub bytes: Option<u64>,
    pub source: CapSource,
}

/// Half of a cgroup limit leaves room for the kernel page cache, allocator
/// slack, and memory outside the budgets; a quarter of host memory leaves the
/// rest of an unconfined host to its other tenants.
pub fn memory_cap(facts: &MemoryFacts) -> MemoryCap {
    match (facts.cgroup_limit, facts.mem_total) {
        (Some(limit), _) => MemoryCap {
            bytes: Some(limit / 2),
            source: CapSource::Cgroup,
        },
        (None, Some(total)) => MemoryCap {
            bytes: Some(total / 4),
            source: CapSource::MemTotal,
        },
        (None, None) => MemoryCap {
            bytes: None,
            source: CapSource::Unknown,
        },
    }
}

/// Smallest node-wide amounts that still fund every worker's progress, for
/// one worker count. They mirror the checks of worker sizing (`app.rs`
/// `partition_limits_with_cause`), multiplied by the worker count, except the
/// registered pool, which one native thread owns and is never divided.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Floors {
    pub plaintext_bytes: u64,
    pub ciphertext_bytes: u64,
    pub dirty_bytes: u64,
    pub request_context_bytes: u64,
    pub placement_cache_bytes: u64,
    pub path_cache_bytes: u64,
    pub registered_bytes: u64,
    pub client_connections: u64,
    pub peer_connections: u64,
    pub outbound_connections: u64,
}

/// What [`fit`] changed, for the startup log.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Fitted {
    /// Host byte budgets before and after the memory cap, when it lowered them.
    pub memory: Option<(u64, u64)>,
    /// Descriptors required before and after lowering connection ceilings.
    pub descriptors: Option<(u64, u64)>,
}

/// Host byte budgets counted against the memory cap. The registered pool
/// counts only when RDMA is enabled.
pub fn host_bytes(limits: &Limits, rdma: bool) -> u64 {
    let n = |value: NonZeroUsize| value.get() as u64;
    [
        n(limits.plaintext_bytes),
        n(limits.ciphertext_bytes),
        n(limits.dirty_bytes),
        n(limits.request_context_bytes),
        n(limits.placement_cache_bytes),
        n(limits.path_cache_bytes),
        if rdma { n(limits.registered_bytes) } else { 0 },
    ]
    .into_iter()
    .fold(0, u64::saturating_add)
}

/// Fit node-wide `limits` (already scaled for `workers`) to the memory cap and
/// the hard descriptor limit. `unset` names the dimensions the environment
/// left unset, recorded before scaling.
///
/// # Errors
/// [`Error::InvalidConfiguration`] after logging when the descriptors needed
/// at the connection floors still exceed `nofile_hard`.
pub fn fit(
    limits: &mut Limits,
    unset: &ScaledLimits,
    workers: usize,
    rdma: bool,
    floors: &Floors,
    cap: MemoryCap,
    nofile_hard: u64,
) -> Result<Fitted> {
    let memory = cap
        .bytes
        .and_then(|cap| cap_memory(limits, unset, rdma, cap, floors));
    if let Some((before, after)) = memory {
        let bytes = cap.bytes.unwrap_or_default();
        eprintln!(
            "racer: stage=memory-sizing source={} cap_bytes={bytes} default_budget_bytes={before} fitted_budget_bytes={after}{}",
            cap.source.name(),
            if after > bytes {
                " warning=floors_exceed_cap"
            } else {
                ""
            }
        );
    }
    let descriptors =
        crate::fd_limit::fit(limits, unset, workers, nofile_hard, floors).map_err(|message| {
            eprintln!("racer: stage=fd-limit error={message}");
            Error::InvalidConfiguration
        })?;
    if let Some((before, after)) = descriptors {
        eprintln!(
            "racer: stage=fd-limit hard_limit={nofile_hard} default_required={before} fitted_required={after} client_connections={} peer_connections={} outbound_connections={}",
            limits.client_connections, limits.peer_connections, limits.outbound_connections
        );
    }
    Ok(Fitted {
        memory,
        descriptors,
    })
}

/// Lower the unset host byte budgets proportionally until the total fits
/// `cap`, holding each at its floor once it reaches it. Returns the totals
/// before and after, or `None` when the defaults already fit or nothing is
/// unset. When the floors alone exceed the cap, every unset budget ends at
/// its floor and the total stays above the cap.
fn cap_memory(
    limits: &mut Limits,
    unset: &ScaledLimits,
    rdma: bool,
    cap: u64,
    floors: &Floors,
) -> Option<(u64, u64)> {
    let before = host_bytes(limits, rdma);
    if before <= cap {
        return None;
    }
    let mut budgets = [
        (
            unset.plaintext_bytes,
            &mut limits.plaintext_bytes,
            floors.plaintext_bytes,
        ),
        (
            unset.ciphertext_bytes,
            &mut limits.ciphertext_bytes,
            floors.ciphertext_bytes,
        ),
        (
            unset.dirty_bytes,
            &mut limits.dirty_bytes,
            floors.dirty_bytes,
        ),
        (
            unset.request_context_bytes,
            &mut limits.request_context_bytes,
            floors.request_context_bytes,
        ),
        (
            unset.placement_cache_bytes,
            &mut limits.placement_cache_bytes,
            floors.placement_cache_bytes,
        ),
        (
            unset.path_cache_bytes,
            &mut limits.path_cache_bytes,
            floors.path_cache_bytes,
        ),
        (
            unset.registered_bytes && rdma,
            &mut limits.registered_bytes,
            floors.registered_bytes,
        ),
    ]
    .into_iter()
    .filter(|(unset, _, _)| *unset)
    .map(|(_, value, floor)| {
        let value_bytes = value.get() as u64;
        (value, value_bytes, floor.clamp(1, value_bytes))
    })
    .collect::<Vec<_>>();
    if budgets.is_empty() {
        return None;
    }
    let adjustable = budgets.iter().map(|(_, value, _)| value).sum::<u64>();
    let target = cap.saturating_sub(before - adjustable);
    // Scale the budgets above their floors by one ratio, pinning any that the
    // ratio would take below its floor, until no further budget is pinned.
    let mut pinned = vec![false; budgets.len()];
    let ratio = loop {
        let held = (0..budgets.len())
            .filter(|&index| pinned[index])
            .map(|index| budgets[index].2)
            .sum::<u64>();
        let free = (0..budgets.len())
            .filter(|&index| !pinned[index])
            .map(|index| budgets[index].1)
            .sum::<u64>();
        let ratio = (target.saturating_sub(held), free.max(1));
        let mut changed = false;
        for (index, (_, value, floor)) in budgets.iter().enumerate() {
            if !pinned[index] && scale(*value, ratio) < *floor {
                pinned[index] = true;
                changed = true;
            }
        }
        if !changed {
            break ratio;
        }
    };
    for (index, (budget, value, floor)) in budgets.iter_mut().enumerate() {
        let fitted = if pinned[index] {
            *floor
        } else {
            scale(*value, ratio).clamp(*floor, *value)
        };
        **budget = NonZeroUsize::new(usize::try_from(fitted).unwrap_or(usize::MAX))
            .unwrap_or(NonZeroUsize::MIN);
    }
    Some((before, host_bytes(limits, rdma)))
}

/// `value * numerator / denominator` without overflow.
fn scale(value: u64, (numerator, denominator): (u64, u64)) -> u64 {
    u64::try_from(u128::from(value) * u128::from(numerator) / u128::from(denominator))
        .unwrap_or(u64::MAX)
}

/// Effective startup sizing: the startup log line and `/debug/config`.
/// Node-wide amounts after fitting; it holds no secrets or paths.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Summary {
    pub io_workers: usize,
    pub crypto_helpers: usize,
    pub memory_cap_bytes: Option<u64>,
    pub memory_cap_source: &'static str,
    pub cgroup_memory_limit_bytes: Option<u64>,
    pub mem_total_bytes: Option<u64>,
    pub plaintext_bytes: usize,
    pub ciphertext_bytes: usize,
    pub dirty_bytes: usize,
    pub request_context_bytes: usize,
    pub placement_cache_bytes: usize,
    pub path_cache_bytes: usize,
    /// None when RDMA is disabled and no pool is registered.
    pub registered_bytes: Option<usize>,
    /// Sum of the host byte budgets above, compared with the memory cap.
    pub host_budget_bytes: u64,
    pub client_connections: usize,
    pub peer_connections: usize,
    pub outbound_connections: usize,
    pub nofile_required: u64,
    pub nofile_hard: u64,
}

impl Summary {
    /// Summarize node-wide `limits` for `workers` I/O workers.
    pub fn new(
        limits: &Limits,
        workers: usize,
        crypto_helpers: usize,
        rdma: bool,
        facts: &MemoryFacts,
        nofile_hard: u64,
    ) -> Self {
        let cap = memory_cap(facts);
        Self {
            io_workers: workers,
            crypto_helpers,
            memory_cap_bytes: cap.bytes,
            memory_cap_source: cap.source.name(),
            cgroup_memory_limit_bytes: facts.cgroup_limit,
            mem_total_bytes: facts.mem_total,
            plaintext_bytes: limits.plaintext_bytes.get(),
            ciphertext_bytes: limits.ciphertext_bytes.get(),
            dirty_bytes: limits.dirty_bytes.get(),
            request_context_bytes: limits.request_context_bytes.get(),
            placement_cache_bytes: limits.placement_cache_bytes.get(),
            path_cache_bytes: limits.path_cache_bytes.get(),
            registered_bytes: rdma.then_some(limits.registered_bytes.get()),
            host_budget_bytes: host_bytes(limits, rdma),
            client_connections: limits.client_connections.get(),
            peer_connections: limits.peer_connections.get(),
            outbound_connections: limits.outbound_connections.get(),
            nofile_required: crate::fd_limit::required(limits, workers),
            nofile_hard,
        }
    }

    /// Pretty JSON with a trailing newline.
    pub fn json(&self) -> String {
        let mut text = serde_json::to_string_pretty(self).unwrap_or_default();
        text.push('\n');
        text
    }

    /// One `key=value` startup log line; unknown values print as `none`.
    pub fn log_line(&self) -> String {
        let mut line = String::from("racer: stage=sizing");
        if let Ok(serde_json::Value::Object(fields)) = serde_json::to_value(self) {
            for (key, value) in fields {
                match value {
                    serde_json::Value::Null => line.push_str(&format!(" {key}=none")),
                    serde_json::Value::String(text) => line.push_str(&format!(" {key}={text}")),
                    value => line.push_str(&format!(" {key}={value}")),
                }
            }
        }
        line
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * MIB;

    fn all_unset() -> ScaledLimits {
        ScaledLimits {
            plaintext_bytes: true,
            ciphertext_bytes: true,
            dirty_bytes: true,
            registered_bytes: true,
            request_context_bytes: true,
            client_connections: true,
            peer_connections: true,
            outbound_connections: true,
            placement_cache_bytes: true,
            path_cache_bytes: true,
            ..ScaledLimits::default()
        }
    }

    /// Defaults scaled to `workers`, as `Config::scale_limits` produces them.
    fn scaled(workers: usize) -> Limits {
        let d = Limits::default();
        let n = |v: NonZeroUsize| NonZeroUsize::new(v.get() * workers).unwrap();
        Limits {
            plaintext_bytes: n(d.plaintext_bytes),
            ciphertext_bytes: n(d.ciphertext_bytes),
            dirty_bytes: n(d.dirty_bytes),
            registered_bytes: n(d.registered_bytes),
            request_context_bytes: n(d.request_context_bytes),
            client_connections: n(d.client_connections),
            peer_connections: n(d.peer_connections),
            outbound_connections: n(d.outbound_connections),
            placement_cache_bytes: n(d.placement_cache_bytes),
            path_cache_bytes: n(d.path_cache_bytes),
            ..d
        }
    }

    fn floors(workers: u64) -> Floors {
        Floors {
            plaintext_bytes: 40 * MIB * workers,
            ciphertext_bytes: 40 * MIB * workers,
            dirty_bytes: 8 * MIB * workers,
            request_context_bytes: 4 * MIB * workers,
            placement_cache_bytes: MIB * workers,
            path_cache_bytes: workers,
            registered_bytes: 18 * MIB,
            client_connections: 12 * workers,
            peer_connections: workers,
            outbound_connections: 8 * workers,
        }
    }

    fn cap(bytes: u64) -> MemoryCap {
        MemoryCap {
            bytes: Some(bytes),
            source: CapSource::Cgroup,
        }
    }

    #[test]
    fn cap_is_half_the_cgroup_limit_else_a_quarter_of_host_memory() {
        let facts = |cgroup_limit, mem_total| MemoryFacts {
            cgroup_limit,
            mem_total,
        };
        assert_eq!(
            memory_cap(&facts(Some(8 * GIB), Some(64 * GIB))),
            cap(4 * GIB)
        );
        assert_eq!(
            memory_cap(&facts(None, Some(64 * GIB))),
            MemoryCap {
                bytes: Some(16 * GIB),
                source: CapSource::MemTotal
            }
        );
        assert_eq!(
            memory_cap(&facts(None, None)),
            MemoryCap {
                bytes: None,
                source: CapSource::Unknown
            }
        );
    }

    #[test]
    fn tightest_limit_walks_ancestors_and_ignores_unlimited_or_malformed() {
        let files = BTreeMap::from([
            ("/cg/pod/c/memory.max", "max\n"),
            ("/cg/pod/c/memory.high", "garbage\n"),
            ("/cg/pod/memory.max", "4096\n"),
            ("/cg/pod/memory.high", "8192\n"),
            ("/cg/memory.max", "2048\n"),
            ("/v1/a/memory.limit_in_bytes", "9223372036854771712\n"),
            ("/v1/memory.limit_in_bytes", "1000\n"),
        ]);
        let read = |path: &Path| files.get(path.to_str()?).map(|text| text.to_string());
        let chain = |paths: &[&str]| paths.iter().map(PathBuf::from).collect::<Vec<_>>();
        assert_eq!(
            tightest_limit(&chain(&["/cg/pod/c", "/cg/pod"]), true, read),
            Some((4096, PathBuf::from("/cg/pod")))
        );
        assert_eq!(
            tightest_limit(&chain(&["/cg/pod/c", "/cg/pod", "/cg"]), true, read),
            Some((2048, PathBuf::from("/cg")))
        );
        assert_eq!(tightest_limit(&chain(&["/cg/pod/c"]), true, read), None);
        assert_eq!(tightest_limit(&chain(&["/v1/a"]), false, read), None);
        assert_eq!(
            tightest_limit(&chain(&["/v1/a", "/v1"]), false, read),
            Some((1000, PathBuf::from("/v1")))
        );
        // v1 files are not read on a v2 hierarchy, nor the reverse.
        assert_eq!(tightest_limit(&chain(&["/v1"]), true, read), None);
        assert_eq!(tightest_limit(&chain(&["/cg"]), false, read), None);
        assert_eq!(tightest_limit(&[], true, read), None);
    }

    #[test]
    fn parses_mem_total() {
        let text = "MemTotal:       65848004 kB\nMemFree:  1 kB\n";
        assert_eq!(parse_mem_total(text), Some(65_848_004 * 1024));
        for bad in [
            "",
            "MemFree: 1 kB",
            "MemTotal: x kB",
            "MemTotal: 1",
            "MemTotal: 1 MB",
        ] {
            assert_eq!(parse_mem_total(bad), None, "{bad:?}");
        }
        assert_eq!(parse_mem_total(&format!("MemTotal: {} kB", u64::MAX)), None);
    }

    #[test]
    fn live_facts_do_not_panic() {
        let facts = MemoryFacts::read();
        if let Some(total) = facts.mem_total {
            assert!(total > 0);
        }
    }

    #[test]
    fn defaults_that_fit_are_unchanged() {
        let mut limits = scaled(4);
        let before = limits.clone();
        let fitted = fit(
            &mut limits,
            &all_unset(),
            4,
            false,
            &floors(4),
            cap(64 * GIB),
            u64::MAX,
        )
        .unwrap();
        assert_eq!(fitted, Fitted::default());
        assert_eq!(limits, before);
        // An unknown cap never lowers anything.
        let unknown = MemoryCap {
            bytes: None,
            source: CapSource::Unknown,
        };
        fit(
            &mut limits,
            &all_unset(),
            4,
            true,
            &floors(4),
            unknown,
            u64::MAX,
        )
        .unwrap();
        assert_eq!(limits, before);
    }

    #[test]
    fn unset_budgets_shrink_proportionally_to_the_cap() {
        let workers = 4;
        let mut limits = scaled(workers);
        let default = limits.clone();
        let total = host_bytes(&limits, false);
        assert_eq!(total, 4 * (128 + 128 + 160 + 32 + 16 + 8) * MIB);
        let target = total / 2;
        let fitted = fit(
            &mut limits,
            &all_unset(),
            workers,
            false,
            &floors(4),
            cap(target),
            u64::MAX,
        )
        .unwrap();
        let (before, after) = fitted.memory.unwrap();
        assert_eq!(before, total);
        assert!(
            after <= target && after > target - 16,
            "{after} vs {target}"
        );
        // Halved, except dimensions held at their floors; the pool is untouched without RDMA.
        assert_eq!(
            limits.plaintext_bytes.get(),
            default.plaintext_bytes.get() / 2
        );
        assert_eq!(limits.dirty_bytes.get(), default.dirty_bytes.get() / 2);
        assert_eq!(
            limits.path_cache_bytes.get(),
            default.path_cache_bytes.get() / 2
        );
        assert_eq!(limits.registered_bytes, default.registered_bytes);
        assert_eq!(limits.client_connections, default.client_connections);
    }

    #[test]
    fn floors_hold_and_the_rest_absorbs_the_cut() {
        let workers = 4;
        let mut limits = scaled(workers);
        let floors = floors(4);
        // Tight enough that plaintext and ciphertext reach their floors.
        let fitted = fit(
            &mut limits,
            &all_unset(),
            workers,
            false,
            &floors,
            cap(512 * MIB),
            u64::MAX,
        )
        .unwrap();
        let (_, after) = fitted.memory.unwrap();
        assert!(after <= 512 * MIB && after > 511 * MIB, "{after}");
        assert_eq!(limits.plaintext_bytes.get() as u64, floors.plaintext_bytes);
        assert_eq!(
            limits.ciphertext_bytes.get() as u64,
            floors.ciphertext_bytes
        );
        assert!(limits.dirty_bytes.get() as u64 > floors.dirty_bytes);
        // A cap below every floor leaves each unset budget at its floor.
        let mut limits = scaled(workers);
        let fitted = fit(
            &mut limits,
            &all_unset(),
            workers,
            false,
            &floors,
            cap(0),
            u64::MAX,
        )
        .unwrap();
        let sum = floors.plaintext_bytes
            + floors.ciphertext_bytes
            + floors.dirty_bytes
            + floors.request_context_bytes
            + floors.placement_cache_bytes
            + floors.path_cache_bytes;
        assert_eq!(fitted.memory.unwrap().1, sum);
    }

    #[test]
    fn explicit_budgets_are_kept_and_count_against_the_cap() {
        let workers = 2;
        let mut limits = scaled(workers);
        let mut unset = all_unset();
        unset.dirty_bytes = false;
        limits.dirty_bytes = NonZeroUsize::new(GIB as usize).unwrap();
        let fitted = fit(
            &mut limits,
            &unset,
            workers,
            false,
            &floors(2),
            cap(GIB + 200 * MIB),
            u64::MAX,
        )
        .unwrap();
        assert!(fitted.memory.is_some());
        assert_eq!(limits.dirty_bytes.get() as u64, GIB);
        assert!(host_bytes(&limits, false) <= GIB + 200 * MIB);
        // Nothing unset: nothing to lower, even over the cap.
        let mut limits = scaled(workers);
        let before = limits.clone();
        let fitted = fit(
            &mut limits,
            &ScaledLimits::default(),
            workers,
            true,
            &floors(2),
            cap(MIB),
            u64::MAX,
        )
        .unwrap();
        assert_eq!(fitted.memory, None);
        assert_eq!(limits, before);
    }

    #[test]
    fn registered_pool_counts_only_with_rdma() {
        let workers = 8;
        let mut limits = scaled(workers);
        let total = host_bytes(&limits, true);
        assert_eq!(total, host_bytes(&limits, false) + 8 * 384 * MIB);
        fit(
            &mut limits,
            &all_unset(),
            workers,
            true,
            &floors(8),
            cap(total / 2),
            u64::MAX,
        )
        .unwrap();
        assert_eq!(limits.registered_bytes.get() as u64, 8 * 384 * MIB / 2);
        // An explicit pool is kept.
        let mut limits = scaled(workers);
        let mut unset = all_unset();
        unset.registered_bytes = false;
        fit(
            &mut limits,
            &unset,
            workers,
            true,
            &floors(8),
            cap(total / 2),
            u64::MAX,
        )
        .unwrap();
        assert_eq!(limits.registered_bytes.get() as u64, 8 * 384 * MIB);
    }

    #[test]
    fn descriptors_fit_by_lowering_peer_connections_first() {
        let workers = 16;
        let mut limits = scaled(workers);
        let required = crate::fd_limit::required(&limits, workers);
        let fitted = fit(
            &mut limits,
            &all_unset(),
            workers,
            false,
            &floors(16),
            cap(u64::MAX),
            8192,
        )
        .unwrap();
        assert_eq!(fitted.descriptors, Some((required, 8192)));
        assert_eq!(crate::fd_limit::required(&limits, workers), 8192);
        assert_eq!(limits.client_connections.get(), 64 * 16);
        assert_eq!(limits.outbound_connections.get(), 64 * 16);
        assert!(limits.peer_connections.get() < 2048 * 16);
    }

    #[test]
    fn summary_reports_effective_sizing_as_json_and_a_log_line() {
        let limits = scaled(2);
        let facts = MemoryFacts {
            cgroup_limit: None,
            mem_total: Some(16 * GIB),
        };
        let summary = Summary::new(&limits, 2, 1, false, &facts, 1 << 20);
        assert_eq!(summary.memory_cap_bytes, Some(4 * GIB));
        assert_eq!(summary.registered_bytes, None);
        assert_eq!(
            summary.nofile_required,
            crate::fd_limit::required(&limits, 2)
        );
        let json: serde_json::Value = serde_json::from_str(&summary.json()).unwrap();
        assert_eq!(json["io_workers"], 2);
        assert_eq!(json["memory_cap_source"], "mem_total");
        assert_eq!(json["peer_connections"], 4096);
        let line = summary.log_line();
        assert!(line.starts_with("racer: stage=sizing "), "{line}");
        for field in [
            " io_workers=2",
            " crypto_helpers=1",
            " memory_cap_source=mem_total",
            " cgroup_memory_limit_bytes=none",
            " registered_bytes=none",
            " nofile_hard=1048576",
        ] {
            assert!(line.contains(field), "{field} missing from {line}");
        }
    }
}
