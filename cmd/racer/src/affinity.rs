//! Linux CPU, cgroup, NUMA, and NIC discovery and calling-thread affinity.
//! Placement puts one I/O lane on each eligible NUMA node and a per-node pool
//! of crypto helpers beside it. Every lane, helper, and the RDMA owner receives
//! its node's eligible CPU mask; no role is pinned to one CPU. Placement policy
//! belongs to the caller, not the runtime. Thread affinity itself is
//! `racer_io::pin`.
pub use racer_io::pin::{current_cpus, pin_cpu, set_cpus};
use racer_io::{Error, Result};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs,
    num::NonZeroU64,
    path::{Path, PathBuf},
};

/// Logical CPU identity and its physical placement, without scheduling policy.
#[derive(Clone, Debug)]
pub struct CpuLocation {
    /// Logical CPU number accepted by Linux affinity syscalls.
    pub cpu: usize,

    /// Physical core IDs are package-local; SMT siblings share this pair.
    pub package: usize,

    /// Physical core number within the package.
    pub core: usize,

    /// NUMA node when sysfs exposes one.
    pub numa_node: Option<usize>,
}

/// Tightest applicable effective cgroup CPU-time quota. None means unlimited.
#[derive(Clone, Copy, Debug)]
pub struct CpuQuota {
    /// CPU time available during each accounting period, in microseconds.
    pub quota: NonZeroU64,

    /// Accounting period in microseconds.
    pub period: NonZeroU64,
}

/// Discovered local hardware, without application placement policy.
#[derive(Clone, Debug)]
pub struct NicLocality {
    /// Network or InfiniBand device name reported by sysfs.
    pub device: String,

    /// Device-local NUMA node, if known.
    pub numa_node: Option<usize>,
}

/// Effective CPU constraints and local devices visible to the calling thread.
#[derive(Clone)]
pub struct EffectiveTopology {
    /// Online CPUs intersected with process affinity and effective cpuset.
    pub cpus: Vec<CpuLocation>,

    /// Tightest ancestor CPU-time quota, or none when every hierarchy is unlimited.
    pub quota: Option<CpuQuota>,

    /// Network and InfiniBand devices, with available NUMA locality.
    pub nics: Vec<NicLocality>,
}

/// NUMA node of the CPU the calling thread runs on. None when the kernel
/// does not report it. Pinned threads get a stable answer.
pub fn current_numa_node() -> Option<usize> {
    let (mut cpu, mut node) = (0u32, 0u32);
    // SAFETY: getcpu writes one u32 through each of the first two pointers;
    // the third (cache) argument is unused since Linux 2.6.24.
    let status = unsafe {
        libc::syscall(
            libc::SYS_getcpu,
            &raw mut cpu,
            &raw mut node,
            std::ptr::null_mut::<libc::c_void>(),
        )
    };
    (status == 0).then_some(node as usize)
}

/// NUMA node of the physical page backing the first byte of `bytes`. None when the kernel
/// does not say, for example when seccomp denies `get_mempolicy`. A page not
/// yet allocated is faulted in as for a read, so call this on memory that
/// has already been written.
pub fn page_numa_node(bytes: &[u8]) -> Option<usize> {
    let address = bytes.as_ptr();
    const MPOL_F_NODE: libc::c_ulong = 1;
    const MPOL_F_ADDR: libc::c_ulong = 2;
    let mut node: libc::c_int = -1;
    // SAFETY: with MPOL_F_NODE | MPOL_F_ADDR the kernel writes one int to
    // `node` and reads no node mask (null, length 0). `address` is only
    // looked up in the caller's address space, never dereferenced here. An
    // empty slice's dangling address fails the lookup and reports None.
    let status = unsafe {
        libc::syscall(
            libc::SYS_get_mempolicy,
            &raw mut node,
            std::ptr::null_mut::<libc::c_ulong>(),
            0usize,
            address,
            MPOL_F_NODE | MPOL_F_ADDR,
        )
    };
    (status == 0 && node >= 0).then_some(node as usize)
}

/// NUMA node of the page resident at `address`, without faulting it in.
/// None when no page is resident there yet, the address is not mapped, or
/// the kernel does not say (for example when seccomp denies `move_pages`).
pub fn resident_numa_node(address: *const u8) -> Option<usize> {
    let mut pages = [address.cast::<libc::c_void>().cast_mut()];
    let mut status: [libc::c_int; 1] = [-1];
    // SAFETY: with a null node list, move_pages only queries: it reads one
    // page address and writes one status int. `address` is looked up in this
    // process's page tables, never dereferenced.
    let result = unsafe {
        libc::syscall(
            libc::SYS_move_pages,
            0 as libc::c_int,
            1 as libc::c_ulong,
            pages.as_mut_ptr(),
            std::ptr::null::<libc::c_int>(),
            status.as_mut_ptr(),
            0 as libc::c_int,
        )
    };
    (result == 0 && status[0] >= 0).then_some(status[0] as usize)
}

/// Automatic helpers per NUMA node: one helper for each group of this many
/// eligible CPUs.
pub const CPUS_PER_HELPER: usize = 8;

/// Cap on automatic helpers per NUMA node. Helpers park when idle and run on
/// their node's full CPU mask, so this cap bounds wake fan-out rather than
/// reserving cores.
pub const MAX_HELPERS_PER_NODE: usize = 8;

/// One planned I/O lane: its NUMA node, the node's eligible CPU mask, and the
/// I/O capacity units the previous per-CPU placement gave that node.
#[derive(Clone, Debug)]
pub struct LanePlacement {
    /// NUMA node, or none when the host has no usable NUMA information.
    pub node: Option<usize>,

    /// All eligible CPUs on the lane's node, sorted.
    pub cpus: BTreeSet<usize>,

    /// Optional caller-filtered local device hint.
    pub nic: Option<NicLocality>,

    /// Share of the node's I/O capacity units for this lane, used for its
    /// bounded io-wq concurrency. Lanes on one node split the node total and
    /// each gets at least one so it can make progress.
    pub io_units: usize,
}

/// One planned crypto helper: its NUMA node mask and every lane it may serve.
#[derive(Clone, Debug)]
pub struct HelperPlacement {
    /// NUMA node, or none when the host has no usable NUMA information.
    pub node: Option<usize>,

    /// All eligible CPUs on the helper's node, sorted.
    pub cpus: BTreeSet<usize>,

    /// Lane indices served by this helper. Several helpers may serve one lane.
    pub lanes: Vec<usize>,
}

/// A complete lane and helper placement before worker identities are assigned.
#[derive(Clone, Debug)]
pub struct PlacementPlan {
    /// One I/O lane per planned NUMA node.
    pub lanes: Vec<LanePlacement>,

    /// Per-node helper pools. Helpers are not paired with one lane.
    pub helpers: Vec<HelperPlacement>,
}

impl PlacementPlan {
    /// Number of I/O lanes the previous per-CPU placement would have created
    /// for the same eligible CPUs, summed over planned NUMA nodes. Lanes on one
    /// node carry apportioned shares, so summing them keeps that node's total.
    /// Node-wide default budgets scale by this count, not by the smaller lane
    /// count, so they stay equal to the previous layout's total.
    pub fn capacity_units(&self) -> usize {
        self.lanes.iter().map(|lane| lane.io_units).sum()
    }
}

/// One discovered NUMA node and its automatic placement state.
struct NodePlan {
    node: Option<usize>,
    cpus: Vec<CpuLocation>,
    mask: BTreeSet<usize>,
    nic: Option<NicLocality>,
    lanes: usize,
    helpers: usize,
}

/// Sort and filter eligible CPUs, group them by NUMA node, and order nodes by
/// NIC locality then node ID.
fn discover_nodes(mut topology: EffectiveTopology, allow_smt: bool) -> Result<Vec<NodePlan>> {
    if topology.cpus.is_empty() {
        return Err(Error::InvalidConfiguration);
    }
    topology.cpus.sort_by_key(|cpu| cpu.cpu);
    if topology
        .cpus
        .windows(2)
        .any(|pair| pair[0].cpu == pair[1].cpu)
    {
        return Err(Error::InvalidConfiguration);
    }
    if !allow_smt {
        let mut cores = HashSet::new();
        topology
            .cpus
            .retain(|cpu| cores.insert((cpu.package, cpu.core)));
    }
    topology.nics.sort_by(|a, b| a.device.cmp(&b.device));
    topology.nics.retain(|nic| nic.numa_node.is_some());
    let nics = topology.nics;
    let mut grouped = BTreeMap::<Option<usize>, Vec<CpuLocation>>::new();
    for cpu in topology.cpus {
        grouped.entry(cpu.numa_node).or_default().push(cpu);
    }
    let mut nodes = grouped
        .into_iter()
        .map(|(node, cpus)| {
            let mask = cpus.iter().map(|cpu| cpu.cpu).collect();
            let nic = nics.iter().find(|nic| nic.numa_node == node).cloned();
            NodePlan {
                node,
                cpus,
                mask,
                nic,
                lanes: 0,
                helpers: 0,
            }
        })
        .collect::<Vec<_>>();
    nodes.sort_by_key(|node| {
        (
            !nics.iter().any(|nic| nic.numa_node == node.node),
            node.node,
        )
    });
    Ok(nodes)
}

/// Whole CPUs the cgroup quota permits, at least one.
fn quota_cpus(quota: Option<CpuQuota>) -> Option<usize> {
    quota.map(|quota| {
        usize::try_from(quota.quota.get() / quota.period.get())
            .unwrap_or(usize::MAX)
            .max(1)
    })
}

/// I/O capacity units for each planned node, replaying how the previous
/// per-CPU placement bounded its lanes by the quota and the thread budget.
/// The first node in priority order consumes the shared budget, exactly as the
/// old loop did, so later nodes can receive zero units.
fn io_capacity_units(
    nodes: &[NodePlan],
    max_threads: usize,
    quota: Option<usize>,
    eligible: usize,
) -> Vec<usize> {
    let mut remaining = max_threads;
    let mut available = quota.unwrap_or(eligible).min(eligible);
    let mut units = vec![0; nodes.len()];
    for (index, node) in nodes.iter().enumerate() {
        if remaining < 2 || available == 0 {
            break;
        }
        let count = node.cpus.len().min(remaining).min(available);
        if count == 0 {
            break;
        }
        // Nearest integral 2:1 split spends both remainder cores for n%3=2.
        units[index] = count.saturating_sub(((count + 1) / 3).max(1)).max(1);
        remaining -= count.max(2);
        available -= count;
    }
    units
}

/// Split one node's I/O capacity units over the lanes placed on it. Each lane
/// gets the integer quotient, the first `units % lanes` get one more, and every
/// lane gets at least one so it can make progress. The progress floor makes the
/// sum exceed `units` when there are more lanes than units.
pub(crate) fn apportion_units(units: usize, lanes: usize) -> Vec<usize> {
    if lanes == 0 {
        return Vec::new();
    }
    let share = units / lanes;
    let extra = units % lanes;
    (0..lanes)
        .map(|lane| (share + usize::from(lane < extra)).max(1))
        .collect()
}

/// Place one I/O lane per NUMA node, with an automatic per-node helper pool,
/// within effective CPU, quota, and thread budgets. Device filtering and lane
/// identity limits remain caller policy.
pub fn place(
    topology: EffectiveTopology,
    max_threads: usize,
    max_lanes: usize,
    allow_smt: bool,
) -> Result<PlacementPlan> {
    if max_threads < 2 || max_lanes == 0 {
        return Err(Error::InvalidConfiguration);
    }
    let quota = quota_cpus(topology.quota);
    let mut nodes = discover_nodes(topology, allow_smt)?;
    let eligible = nodes.iter().map(|node| node.cpus.len()).sum();
    let thread_cap = quota.map_or(max_threads, |quota| max_threads.min(quota));
    if thread_cap < 2 {
        return Err(Error::InvalidConfiguration);
    }
    nodes.truncate(max_lanes);
    if nodes.is_empty() {
        return Err(Error::InvalidConfiguration);
    }
    for node in &mut nodes {
        node.lanes = 1;
        node.helpers = node
            .cpus
            .len()
            .div_ceil(CPUS_PER_HELPER)
            .clamp(1, MAX_HELPERS_PER_NODE);
    }
    let mut total = nodes
        .iter()
        .map(|node| node.lanes + node.helpers)
        .sum::<usize>();
    // Shed helper threads on the lowest-priority nodes first. Helpers are not
    // pinned, so one helper per node is still a working pool.
    while total > thread_cap {
        let Some(index) = nodes.iter().rposition(|node| node.helpers > 1) else {
            break;
        };
        nodes[index].helpers -= 1;
        total -= 1;
    }
    // Drop whole nodes, lane and helpers together, only after every surviving
    // node has one helper. Keep at least one lane and one helper.
    while total > thread_cap && nodes.len() > 1 {
        let removed = nodes.pop().ok_or(Error::InvalidConfiguration)?;
        total -= removed.lanes + removed.helpers;
    }
    if total > thread_cap || nodes.is_empty() {
        return Err(Error::InvalidConfiguration);
    }
    let units = io_capacity_units(&nodes, max_threads, quota, eligible);
    let mut placements = PlacementPlan {
        lanes: Vec::with_capacity(nodes.len()),
        helpers: Vec::new(),
    };
    for (index, node) in nodes.iter().enumerate() {
        placements.lanes.push(LanePlacement {
            node: node.node,
            cpus: node.mask.clone(),
            nic: node.nic.clone(),
            io_units: units[index],
        });
        for _ in 0..node.helpers {
            placements.helpers.push(HelperPlacement {
                node: node.node,
                cpus: node.mask.clone(),
                lanes: vec![index],
            });
        }
    }
    Ok(placements)
}

/// Why an explicit lane and helper count cannot be placed. The message names
/// the constraint that does not fit, since the typed error carries no detail.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PlacementError(pub String);

impl std::fmt::Display for PlacementError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for PlacementError {}

/// Exact lane and helper counts, with lanes round-robin over the
/// highest-priority NUMA nodes that receive a helper. The number of active
/// nodes is the smallest of the lane count, the helper count, and the node
/// count, so fewer helpers than nodes never fails placement. Helpers are
/// spread over those nodes in proportion to their lane counts, with at least
/// one helper per node. Each node's I/O capacity units are divided among its
/// lanes, and every role runs on its node's full eligible CPU mask.
pub fn place_exact(
    topology: EffectiveTopology,
    max_threads: usize,
    lanes: usize,
    helpers: usize,
    allow_smt: bool,
) -> std::result::Result<PlacementPlan, PlacementError> {
    let fail = |message: String| Err(PlacementError(message));
    let Some(total) = lanes.checked_add(helpers) else {
        return fail(format!(
            "io_workers={lanes} + crypto_helpers={helpers} overflows"
        ));
    };
    if lanes == 0 || helpers == 0 {
        return fail(format!(
            "io_workers={lanes} and crypto_helpers={helpers} must both be at least 1"
        ));
    }
    if total > max_threads {
        return fail(format!(
            "io_workers={lanes} + crypto_helpers={helpers} = {total} exceeds the worker thread \
             budget {max_threads} (max_threads minus the RDMA owner when RDMA is enabled)"
        ));
    }
    let quota = quota_cpus(topology.quota);
    if let Some(q) = quota
        && total > q
    {
        let raw = topology.quota.expect("quota CPU count");
        return fail(format!(
            "{total} threads exceed the cgroup CPU quota {}/{} ({q} whole CPUs)",
            raw.quota, raw.period
        ));
    }
    let nodes = discover_nodes(topology, allow_smt)
        .map_err(|_| PlacementError("eligible CPU topology is invalid".into()))?;
    let eligible = nodes.iter().map(|node| node.cpus.len()).sum();
    let active = lanes.min(helpers).min(nodes.len());
    if active == 0 {
        return fail("io_workers need at least one eligible CPU".into());
    }
    let nodes = &nodes[..active];
    let mut lane_nodes = Vec::with_capacity(lanes);
    for lane in 0..lanes {
        lane_nodes.push(lane % active);
    }
    let mut lane_counts = vec![0usize; active];
    for &node in &lane_nodes {
        lane_counts[node] += 1;
    }
    let helper_counts =
        allocate_helpers(&lane_counts, helpers).expect("active nodes never outnumber helpers");
    let units = io_capacity_units(nodes, max_threads, quota, eligible);
    let shares = (0..active)
        .map(|node| apportion_units(units[node], lane_counts[node]))
        .collect::<Vec<_>>();
    let mut next_share = vec![0usize; active];
    let mut per_node_lanes = vec![Vec::new(); active];
    for (lane, &node) in lane_nodes.iter().enumerate() {
        per_node_lanes[node].push(lane);
    }
    let mut placements = PlacementPlan {
        lanes: Vec::with_capacity(lanes),
        helpers: Vec::with_capacity(helpers),
    };
    for &node in &lane_nodes {
        let plan = &nodes[node];
        let share = shares[node][next_share[node]];
        next_share[node] += 1;
        placements.lanes.push(LanePlacement {
            node: plan.node,
            cpus: plan.mask.clone(),
            nic: plan.nic.clone(),
            io_units: share,
        });
    }
    for (node, count) in helper_counts.into_iter().enumerate() {
        for _ in 0..count {
            placements.helpers.push(HelperPlacement {
                node: nodes[node].node,
                cpus: nodes[node].mask.clone(),
                lanes: per_node_lanes[node].clone(),
            });
        }
    }
    Ok(placements)
}

/// Helpers per active node: proportional to lane counts, with at least one
/// helper per node. None when there are fewer helpers than nodes with lanes.
fn allocate_helpers(lanes: &[usize], helpers: usize) -> Option<Vec<usize>> {
    if lanes.is_empty() || helpers < lanes.len() {
        return None;
    }
    let total = lanes.iter().sum::<usize>();
    if total == 0 {
        return None;
    }
    let mut counts = lanes
        .iter()
        .map(|&node_lanes| helpers * node_lanes / total)
        .collect::<Vec<_>>();
    let mut assigned = counts.iter().sum::<usize>();
    for count in &mut counts {
        if *count == 0 {
            *count = 1;
            assigned += 1;
        }
    }
    // A one-helper floor can raise the total above the requested count. Take
    // the excess back from the largest pools, preserving at least one each.
    while assigned > helpers {
        let index = (0..counts.len())
            .filter(|&index| counts[index] > 1)
            .max_by_key(|&index| counts[index])?;
        counts[index] -= 1;
        assigned -= 1;
    }
    if assigned < helpers {
        let mut remainders = lanes
            .iter()
            .enumerate()
            .map(|(index, &node_lanes)| ((helpers * node_lanes) % total, index))
            .collect::<Vec<_>>();
        remainders.sort_by_key(|&(remainder, index)| (std::cmp::Reverse(remainder), index));
        for &(_, index) in remainders.iter().take(helpers - assigned) {
            counts[index] += 1;
        }
    }
    Some(counts)
}

/// Placement regressions independent of application worker IDs and rails.
#[cfg(test)]
mod placement_tests {
    use super::*;

    fn node(cpus: impl IntoIterator<Item = usize>, node: usize) -> Vec<CpuLocation> {
        cpus.into_iter()
            .map(|cpu| CpuLocation {
                cpu,
                package: node,
                core: cpu % 72,
                numa_node: Some(node),
            })
            .collect()
    }

    fn topology(cpus: Vec<CpuLocation>, quota: Option<(u64, u64)>) -> EffectiveTopology {
        EffectiveTopology {
            cpus,
            quota: quota.map(|(quota, period)| CpuQuota {
                quota: NonZeroU64::new(quota).unwrap(),
                period: NonZeroU64::new(period).unwrap(),
            }),
            nics: vec![],
        }
    }

    fn helper_counts(plan: &PlacementPlan) -> BTreeMap<Option<usize>, usize> {
        let mut counts = BTreeMap::new();
        for helper in &plan.helpers {
            *counts.entry(helper.node).or_default() += 1;
        }
        counts
    }

    /// The calling thread's node and a written page's node are reported on
    /// Linux and agree for memory this thread first touched, unless the
    /// kernel interleaves or binds it.
    #[test]
    fn numa_queries_report_nodes() {
        let node = current_numa_node().expect("getcpu");
        let online = std::fs::read_to_string("/sys/devices/system/node/online")
            .ok()
            .and_then(|list| parse_cpu_list(&list).ok());
        if let Some(online) = &online {
            assert!(online.contains(&node), "node {node} not online");
        }
        let page = vec![1u8; 4096];
        // Seccomp may deny get_mempolicy; then the answer is unknown.
        if let (Some(found), Some(online)) = (page_numa_node(&page), &online) {
            assert!(online.contains(&found));
        }
        // move_pages reports a written page without faulting, and never a
        // page that is not resident.
        if let (Some(found), Some(online)) = (resident_numa_node(page.as_ptr()), &online) {
            assert!(online.contains(&found));
        }
        // SAFETY: a fresh anonymous mapping, unmapped below and never touched.
        let untouched = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                4096,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(untouched, libc::MAP_FAILED);
        assert_eq!(resident_numa_node(untouched.cast()), None);
        // The query did not fault it in either.
        assert_eq!(resident_numa_node(untouched.cast()), None);
        // SAFETY: unmaps exactly the mapping above.
        unsafe { libc::munmap(untouched, 4096) };
    }

    /// A four-CPU node gets one I/O lane and one helper, both on the full mask.
    #[test]
    fn small_node_gets_one_lane_and_one_helper_with_the_node_mask() {
        let plan = place(topology(node(0..4, 0), None), usize::MAX, usize::MAX, false).unwrap();
        assert_eq!(plan.lanes.len(), 1);
        assert_eq!(plan.helpers.len(), 1);
        assert_eq!(plan.lanes[0].node, Some(0));
        assert_eq!(plan.lanes[0].cpus, BTreeSet::from([0, 1, 2, 3]));
        assert_eq!(plan.helpers[0].node, Some(0));
        assert_eq!(plan.helpers[0].cpus, BTreeSet::from([0, 1, 2, 3]));
        assert_eq!(plan.helpers[0].lanes, vec![0]);
        assert_eq!(plan.lanes[0].io_units, 3);
        assert_eq!(plan.capacity_units(), 3);
    }

    /// Two 72-CPU nodes get two lanes and the per-node helper cap, with each
    /// role restricted to its own node's mask.
    #[test]
    fn two_large_nodes_get_one_lane_and_eight_helpers_each() {
        let cpus: Vec<CpuLocation> = node(0..72, 0).into_iter().chain(node(72..144, 1)).collect();
        let plan = place(topology(cpus, None), usize::MAX, usize::MAX, false).unwrap();
        assert_eq!(plan.lanes.len(), 2);
        assert_eq!(plan.helpers.len(), CPUS_PER_HELPER * 2);
        assert_eq!(
            helper_counts(&plan),
            BTreeMap::from([(Some(0), CPUS_PER_HELPER), (Some(1), CPUS_PER_HELPER)])
        );
        for (lane, expected) in plan
            .lanes
            .iter()
            .zip([(0usize, 0usize..72), (1usize, 72usize..144)])
        {
            assert_eq!(lane.node, Some(expected.0));
            assert_eq!(lane.cpus, expected.1.collect());
            assert_eq!(lane.io_units, 48);
        }
        for helper in &plan.helpers {
            let (node, range) = match helper.node {
                Some(0) => (0, 0usize..72),
                Some(1) => (1, 72usize..144),
                other => panic!("unexpected node {other:?}"),
            };
            assert_eq!(helper.cpus, range.collect());
            assert_eq!(helper.lanes, vec![node]);
        }
        assert_eq!(plan.capacity_units(), 96);
    }

    /// NIC-local nodes come first even when their node ID is higher.
    #[test]
    fn nic_local_nodes_lead_placement_and_helpers() {
        let mut topology = topology(
            {
                let cpus: Vec<CpuLocation> =
                    node(0..8, 0).into_iter().chain(node(8..16, 1)).collect();
                cpus
            },
            None,
        );
        topology.nics.push(NicLocality {
            device: "mlx5_0".into(),
            numa_node: Some(1),
        });
        let plan = place(topology, usize::MAX, usize::MAX, false).unwrap();
        assert_eq!(plan.lanes[0].node, Some(1));
        assert_eq!(plan.lanes[1].node, Some(0));
        assert_eq!(plan.helpers[0].node, Some(1));
        assert_eq!(plan.lanes[0].nic.as_ref().unwrap().device, "mlx5_0");
    }

    /// SMT filtering removes siblings from the lane and helper masks.
    #[test]
    fn smt_filtering_removes_siblings_from_masks() {
        let cpus: Vec<CpuLocation> = (0..8)
            .map(|cpu| CpuLocation {
                cpu,
                package: 0,
                core: cpu % 4,
                numa_node: Some(0),
            })
            .collect();
        let physical = place(topology(cpus.clone(), None), usize::MAX, usize::MAX, false).unwrap();
        assert_eq!(physical.lanes[0].cpus, BTreeSet::from([0, 1, 2, 3]));
        assert_eq!(physical.helpers[0].cpus, BTreeSet::from([0, 1, 2, 3]));
        let logical = place(topology(cpus, None), usize::MAX, usize::MAX, true).unwrap();
        assert_eq!(
            logical.lanes[0].cpus,
            BTreeSet::from([0, 1, 2, 3, 4, 5, 6, 7])
        );
        assert_eq!(logical.helpers[0].cpus, logical.lanes[0].cpus);
    }

    /// A quota shrinks helper pools before it drops any node.
    #[test]
    fn quota_reduces_helpers_first_and_keeps_the_node_mask() {
        let plan = place(
            topology(node(0..72, 0), Some((5, 1))),
            usize::MAX,
            usize::MAX,
            false,
        )
        .unwrap();
        assert_eq!(plan.lanes.len(), 1);
        assert_eq!(plan.helpers.len(), 4);
        assert_eq!(plan.lanes[0].io_units, 3);
        assert_eq!(plan.capacity_units(), 3);
        let plan = place(
            topology(node(0..72, 0), Some((2, 1))),
            usize::MAX,
            usize::MAX,
            false,
        )
        .unwrap();
        assert_eq!(plan.lanes.len(), 1);
        assert_eq!(plan.helpers.len(), 1);
        assert_eq!(plan.lanes[0].cpus, (0..72).collect::<BTreeSet<_>>());
        assert!(
            place(
                topology(node(0..72, 0), Some((1, 1))),
                usize::MAX,
                usize::MAX,
                false,
            )
            .is_err()
        );
    }

    /// The thread budget shrinks helpers before dropping the lowest-priority
    /// node, lane and helper pool together.
    #[test]
    fn thread_budget_shrinks_helpers_then_drops_nodes() {
        let cpus: Vec<CpuLocation> = node(0..72, 0).into_iter().chain(node(72..144, 1)).collect();
        let plan = place(topology(cpus.clone(), None), 10, usize::MAX, false).unwrap();
        assert_eq!(plan.lanes.len(), 2);
        assert_eq!(
            helper_counts(&plan),
            BTreeMap::from([(Some(0), 7), (Some(1), 1)])
        );
        let plan = place(topology(cpus.clone(), None), 3, usize::MAX, false).unwrap();
        assert_eq!(plan.lanes.len(), 1);
        assert_eq!(plan.lanes[0].node, Some(0));
        assert_eq!(plan.helpers.len(), 1);
        assert_eq!(plan.helpers[0].node, Some(0));
        // A non-NIC-local higher node id is dropped before a lower one.
        let mut with_nic = topology(cpus, None);
        with_nic.nics.push(NicLocality {
            device: "mlx5_0".into(),
            numa_node: Some(1),
        });
        let plan = place(with_nic, 3, usize::MAX, false).unwrap();
        assert_eq!(plan.lanes.len(), 1);
        assert_eq!(plan.lanes[0].node, Some(1));
        assert_eq!(plan.helpers[0].node, Some(1));
        assert!(place(topology(node(0..4, 0), None), 1, usize::MAX, false).is_err());
    }

    /// Capacity units reproduce the old per-CPU lane count under quota and
    /// thread budgets.
    #[test]
    fn capacity_units_match_the_previous_lane_counts() {
        let four = place(topology(node(0..4, 0), None), usize::MAX, usize::MAX, false).unwrap();
        assert_eq!(four.capacity_units(), 3);
        let large: Vec<CpuLocation> = node(0..72, 0).into_iter().chain(node(72..144, 1)).collect();
        assert_eq!(
            place(topology(large.clone(), None), usize::MAX, usize::MAX, false)
                .unwrap()
                .capacity_units(),
            96
        );
        assert_eq!(
            place(topology(large.clone(), None), 30, usize::MAX, false)
                .unwrap()
                .capacity_units(),
            20
        );
        assert_eq!(
            place(
                topology(large, Some((16, 1))),
                usize::MAX,
                usize::MAX,
                false
            )
            .unwrap()
            .capacity_units(),
            11
        );
    }

    /// Explicit lanes go round-robin over helper-backed nodes, and helpers are
    /// apportioned by lane count with at least one per node.
    #[test]
    fn explicit_counts_spread_lanes_and_helpers_by_node_lane_count() {
        let cpus: Vec<CpuLocation> = node(0..4, 0).into_iter().chain(node(4..8, 1)).collect();
        let plan = place_exact(topology(cpus.clone(), None), 20, 5, 3, false).unwrap();
        assert_eq!(plan.lanes.len(), 5);
        assert_eq!(
            plan.lanes.iter().map(|lane| lane.node).collect::<Vec<_>>(),
            vec![Some(0), Some(1), Some(0), Some(1), Some(0)]
        );
        assert_eq!(
            helper_counts(&plan),
            BTreeMap::from([(Some(0), 2), (Some(1), 1)])
        );
        assert_eq!(plan.helpers[0].lanes, vec![0, 2, 4]);
        assert_eq!(plan.helpers[1].lanes, vec![0, 2, 4]);
        assert_eq!(plan.helpers[2].lanes, vec![1, 3]);
        for lane in &plan.lanes {
            assert_eq!(
                lane.cpus,
                if lane.node == Some(0) {
                    (0..4).collect()
                } else {
                    (4..8).collect()
                }
            );
        }
        assert_eq!(plan.capacity_units(), 6);
        // Helpers may outnumber lanes now.
        let many = place_exact(topology(cpus, None), 20, 2, 5, false).unwrap();
        assert_eq!(many.helpers.len(), 5);
    }

    /// Fewer helpers than NUMA nodes limit lanes to the highest-priority
    /// nodes that can each receive a helper.
    #[test]
    fn explicit_counts_limit_lanes_to_helper_backed_nodes() {
        let cpus: Vec<CpuLocation> = node(0..4, 0).into_iter().chain(node(4..8, 1)).collect();
        let plan = place_exact(topology(cpus, None), 20, 2, 1, false).unwrap();
        assert_eq!(
            plan.lanes.iter().map(|lane| lane.node).collect::<Vec<_>>(),
            vec![Some(0), Some(0)]
        );
        assert!(
            plan.lanes
                .iter()
                .all(|lane| lane.cpus == BTreeSet::from([0, 1, 2, 3]))
        );
        assert_eq!(helper_counts(&plan), BTreeMap::from([(Some(0), 1)]));
        assert_eq!(plan.helpers[0].lanes, vec![0, 1]);
    }

    /// Four lanes and two helpers on three nodes spread over the first two
    /// nodes, one helper each; the third node receives nothing.
    #[test]
    fn explicit_counts_spread_lanes_over_helper_backed_nodes_only() {
        let cpus: Vec<CpuLocation> = node(0..4, 0)
            .into_iter()
            .chain(node(4..8, 1))
            .chain(node(8..12, 2))
            .collect();
        let plan = place_exact(topology(cpus, None), 20, 4, 2, false).unwrap();
        assert_eq!(
            plan.lanes.iter().map(|lane| lane.node).collect::<Vec<_>>(),
            vec![Some(0), Some(1), Some(0), Some(1)]
        );
        assert_eq!(
            helper_counts(&plan),
            BTreeMap::from([(Some(0), 1), (Some(1), 1)])
        );
        assert_eq!(plan.helpers[0].lanes, vec![0, 2]);
        assert_eq!(plan.helpers[1].lanes, vec![1, 3]);
        assert!(!plan.lanes.iter().any(|lane| lane.node == Some(2)));
    }

    /// More helpers than lanes keep both nodes and apportion the pool by lane
    /// count.
    #[test]
    fn explicit_counts_keep_both_nodes_when_helpers_outnumber_lanes() {
        let cpus: Vec<CpuLocation> = node(0..4, 0).into_iter().chain(node(4..8, 1)).collect();
        let plan = place_exact(topology(cpus, None), 20, 3, 5, false).unwrap();
        assert_eq!(
            plan.lanes.iter().map(|lane| lane.node).collect::<Vec<_>>(),
            vec![Some(0), Some(1), Some(0)]
        );
        assert_eq!(
            helper_counts(&plan),
            BTreeMap::from([(Some(0), 3), (Some(1), 2)])
        );
        assert!(
            plan.helpers[..3]
                .iter()
                .all(|helper| helper.node == Some(0) && helper.lanes == vec![0, 2])
        );
        assert!(
            plan.helpers[3..]
                .iter()
                .all(|helper| helper.node == Some(1) && helper.lanes == vec![1])
        );
    }

    /// Explicit lanes on one node split that node's units instead of each
    /// claiming the whole total. Automatic placement keeps one lane with the
    /// full node total, and the progress floor covers nodes with more lanes
    /// than units.
    #[test]
    fn explicit_lanes_split_node_units_with_a_progress_floor() {
        let large = topology(node(0..72, 0), None);
        let plan = place_exact(large.clone(), usize::MAX, 10, 10, false).unwrap();
        assert_eq!(
            plan.lanes
                .iter()
                .map(|lane| lane.io_units)
                .collect::<Vec<_>>(),
            vec![5, 5, 5, 5, 5, 5, 5, 5, 4, 4]
        );
        assert_eq!(
            plan.lanes.iter().map(|lane| lane.io_units).sum::<usize>(),
            48
        );
        assert_eq!(plan.capacity_units(), 48);
        assert!(plan.lanes.iter().all(|lane| lane.cpus == (0..72).collect()));

        let automatic = place(large, usize::MAX, usize::MAX, false).unwrap();
        assert_eq!(automatic.lanes.len(), 1);
        assert_eq!(automatic.lanes[0].io_units, 48);
        assert_eq!(automatic.capacity_units(), 48);

        let crowded = place_exact(topology(node(0..4, 0), None), 20, 5, 1, false).unwrap();
        assert_eq!(
            crowded
                .lanes
                .iter()
                .map(|lane| lane.io_units)
                .collect::<Vec<_>>(),
            vec![1; 5]
        );
    }

    /// Explicit placement keeps the thread and quota errors.
    #[test]
    fn explicit_counts_reject_thread_and_quota_overflow() {
        let cpus = node(0..8, 0);
        assert!(place_exact(topology(cpus.clone(), None), 5, 4, 2, false).is_err());
        assert!(
            place_exact(topology(cpus.clone(), Some((3, 1))), 100, 2, 2, false)
                .unwrap_err()
                .to_string()
                .contains("quota")
        );
        assert!(place_exact(topology(cpus, None), 100, 0, 1, false).is_err());
    }

    /// Without NUMA information all eligible CPUs are one node.
    #[test]
    fn unknown_numa_is_one_node_with_the_full_mask() {
        let cpus = (0..8)
            .map(|cpu| CpuLocation {
                cpu,
                package: 0,
                core: cpu,
                numa_node: None,
            })
            .collect();
        let plan = place_exact(topology(cpus, None), 20, 3, 2, false).unwrap();
        assert_eq!(plan.lanes.len(), 3);
        assert!(plan.lanes.iter().all(|lane| lane.node.is_none()));
        assert!(plan.helpers.iter().all(|helper| helper.node.is_none()));
        assert_eq!(plan.helpers[0].lanes, vec![0, 1, 2]);
        assert_eq!(plan.lanes[0].cpus, (0..8).collect());
    }

    /// Caller identity limits do not overflow, and malformed CPU sets fail
    /// before placement.
    #[test]
    fn lane_caps_and_invalid_topology_are_explicit() {
        let hardware = topology(node(0..9, 0), None);
        assert!(place(hardware.clone(), 9, 0, false).is_err());
        for cap in 1..=2 {
            assert_eq!(
                place(hardware.clone(), 9, cap, false).unwrap().lanes.len(),
                1
            );
        }
        assert_eq!(place(hardware.clone(), 9, 9, false).unwrap().lanes.len(), 1);
        assert!(matches!(
            place(hardware.clone(), 1, 9, false),
            Err(Error::InvalidConfiguration)
        ));
        let mut duplicate = hardware.clone();
        duplicate.cpus[1].cpu = 0;
        assert!(matches!(
            place(duplicate, 9, 9, true),
            Err(Error::InvalidConfiguration)
        ));
        let mut empty = hardware;
        empty.cpus.clear();
        assert!(matches!(
            place(empty, 9, 9, false),
            Err(Error::InvalidConfiguration)
        ));
    }
}

impl EffectiveTopology {
    /// Discover constraints from the calling thread's actual Linux namespace.
    /// Walk every visible ancestor: leaf cpu.max alone misses parent restrictions.
    pub fn discover() -> Result<Self> {
        let mut allowed = current_cpus()?;
        let online = parse_cpu_list(
            &fs::read_to_string("/sys/devices/system/cpu/online").map_err(|_| Error::Io)?,
        )?;
        allowed.retain(|cpu| online.contains(cpu));
        let memberships = fs::read_to_string("/proc/thread-self/cgroup").map_err(|_| Error::Io);
        let mounts = fs::read_to_string("/proc/self/mountinfo").map_err(|_| Error::Io);
        let (allowed, quota) = constrain(allowed, memberships, mounts);
        if allowed.is_empty() {
            return Err(Error::InvalidConfiguration);
        }
        let cpus = cpu_locations(Path::new("/sys/devices/system/cpu"), allowed)?;
        let mut nics = Vec::new();
        for directory in ["/sys/class/net", "/sys/class/infiniband"] {
            nics.extend(discover_nics(Path::new(directory))?);
        }
        Ok(Self { cpus, quota, nics })
    }
}

/// Apply cgroup cpusets and the tightest CPU quota to `allowed`. When the
/// hierarchy cannot be resolved, warn and keep the affinity mask and online
/// CPUs with no quota rather than refuse to start.
fn constrain(
    allowed: BTreeSet<usize>,
    memberships: Result<String>,
    mounts: Result<String>,
) -> (BTreeSet<usize>, Option<CpuQuota>) {
    let resolved = memberships.and_then(|memberships| {
        let mut constrained = allowed.clone();
        let quota = cgroup_constraints(&memberships, &mounts?, &mut constrained)?;
        Ok((constrained, quota))
    });
    resolved.unwrap_or_else(|error| {
        eprintln!(
            "racer: stage=topology warning=cgroup_cpu_unresolved error={error:?} fallback=affinity_mask_without_quota"
        );
        (allowed, None)
    })
}

/// Narrow `allowed` by every visible cpuset and return the tightest CPU quota.
/// Walk every visible ancestor: leaf cpu.max alone misses parent restrictions.
fn cgroup_constraints(
    memberships: &str,
    mounts: &str,
    allowed: &mut BTreeSet<usize>,
) -> Result<Option<CpuQuota>> {
    let mut quota = None;
    for (leaf, root, v2, cpu, cpuset) in cgroup_paths(memberships, mounts)? {
        // The caller falls back to the affinity mask when membership is unresolved.
        if !fs::metadata(&leaf).map_err(|_| Error::Io)?.is_dir() {
            return Err(Error::InvalidConfiguration);
        }
        for directory in leaf.ancestors().take_while(|path| path.starts_with(&root)) {
            if cpu {
                let candidate = if v2 {
                    optional_text(&directory.join("cpu.max"))?
                        .map(|value| parse_v2_quota(&value))
                        .transpose()?
                        .flatten()
                } else {
                    match (
                        optional_text(&directory.join("cpu.cfs_quota_us"))?,
                        optional_text(&directory.join("cpu.cfs_period_us"))?,
                    ) {
                        (Some(q), Some(p)) => parse_v1_quota(&q, &p)?,
                        (None, None) => None,
                        _ => return Err(Error::InvalidConfiguration),
                    }
                };
                tighten_quota(&mut quota, candidate);
            }
            if cpuset {
                let names: &[&str] = if v2 {
                    &["cpuset.cpus.effective", "cpuset.cpus"]
                } else {
                    &["cpuset.effective_cpus", "cpuset.cpus"]
                };
                for name in names {
                    if let Some(value) = optional_text(&directory.join(name))?
                        && !value.trim().is_empty()
                    {
                        let set = parse_cpu_list(&value)?;
                        allowed.retain(|cpu| set.contains(cpu));
                    }
                }
            }
        }
    }
    Ok(quota)
}

/// Locate each CPU under the sysfs CPU directory `root`. When any package or
/// core ID is unreadable, warn and treat every CPU as its own core, so SMT
/// filtering never merges CPUs whose siblings are unknown.
fn cpu_locations(root: &Path, allowed: BTreeSet<usize>) -> Result<Vec<CpuLocation>> {
    let mut unknown = false;
    let mut cpus = allowed
        .into_iter()
        .map(|cpu| {
            let path = root.join(format!("cpu{cpu}"));
            let package = read_number(&path.join("topology/physical_package_id"));
            let core = read_number(&path.join("topology/core_id"));
            unknown |= package.is_err() || core.is_err();
            Ok(CpuLocation {
                cpu,
                package: package.unwrap_or(0),
                core: core.unwrap_or(cpu),
                numa_node: fs::read_dir(&path)
                    .map_err(|_| Error::Io)?
                    .filter_map(|entry| entry.ok())
                    .filter_map(|entry| {
                        entry
                            .file_name()
                            .to_str()?
                            .strip_prefix("node")?
                            .parse()
                            .ok()
                    })
                    .min(),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    if unknown {
        eprintln!(
            "racer: stage=topology warning=cpu_topology_unreadable fallback=one_core_per_cpu"
        );
        for location in &mut cpus {
            location.package = 0;
            location.core = location.cpu;
        }
    }
    Ok(cpus)
}

fn discover_nics(directory: &Path) -> Result<Vec<NicLocality>> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(Error::Io),
    };
    let mut nics = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|_| Error::Io)?;
        // Sysfs class directories also contain controls such as bonding_masters.
        // Follow device symlinks, but do not treat regular files as devices.
        if !fs::metadata(entry.path()).map_err(|_| Error::Io)?.is_dir() {
            continue;
        }
        let numa_node = optional_text(&entry.path().join("device/numa_node"))?
            .and_then(|value| value.trim().parse::<usize>().ok());
        nics.push(NicLocality {
            device: entry.file_name().to_string_lossy().into_owned(),
            numa_node,
        });
    }
    Ok(nics)
}

/// Read an optional kernel attribute, distinguishing absence from I/O failure.
fn optional_text(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(Error::Io),
    }
}

/// Parse a required nonnegative sysfs topology attribute.
fn read_number(path: &Path) -> Result<usize> {
    fs::read_to_string(path)
        .map_err(|_| Error::Io)?
        .trim()
        .parse()
        .map_err(|_| Error::InvalidConfiguration)
}

/// Parse Linux's comma-separated CPU ranges, rejecting reversal and huge indices.
fn parse_cpu_list(value: &str) -> Result<BTreeSet<usize>> {
    let mut cpus = BTreeSet::new();
    if value.trim().is_empty() {
        return Ok(cpus);
    }
    for part in value.trim().split(',') {
        let (start, end) = part.split_once('-').unwrap_or((part, part));
        let start = start
            .parse::<usize>()
            .map_err(|_| Error::InvalidConfiguration)?;
        let end = end
            .parse::<usize>()
            .map_err(|_| Error::InvalidConfiguration)?;
        if start > end || end > 1_048_575 {
            return Err(Error::InvalidConfiguration);
        }
        cpus.extend(start..=end);
    }
    Ok(cpus)
}

/// Parse exactly two cpu.max fields without allocating an intermediate collection.
fn parse_v2_quota(value: &str) -> Result<Option<CpuQuota>> {
    let mut fields = value.split_whitespace();
    let (Some(quota), Some(period), None) = (fields.next(), fields.next(), fields.next()) else {
        return Err(Error::InvalidConfiguration);
    };
    parse_v1_quota(if quota == "max" { "-1" } else { quota }, period)
}

/// Validate a quota and positive period, including the v1 unlimited sentinel.
fn parse_v1_quota(quota: &str, period: &str) -> Result<Option<CpuQuota>> {
    let period = period
        .trim()
        .parse::<NonZeroU64>()
        .map_err(|_| Error::InvalidConfiguration)?;
    if quota.trim() == "-1" {
        return Ok(None);
    }
    Ok(Some(CpuQuota {
        quota: quota
            .trim()
            .parse()
            .map_err(|_| Error::InvalidConfiguration)?,
        period,
    }))
}

/// Retain the smaller exact ratio using wide products to avoid rounding or overflow.
fn tighten_quota(current: &mut Option<CpuQuota>, candidate: Option<CpuQuota>) {
    if let Some(candidate) = candidate
        && current.is_none_or(|old| {
            u128::from(candidate.quota.get()) * u128::from(old.period.get())
                < u128::from(old.quota.get()) * u128::from(candidate.period.get())
        })
    {
        *current = Some(candidate);
    }
}

/// Membership leaf, mount boundary, unified flag, and CPU/cpuset controller flags.
type CgroupPath = (PathBuf, PathBuf, bool, bool, bool);

/// Resolve only covering cgroup mounts and reject hidden applicable controllers.
fn cgroup_paths(memberships: &str, mounts: &str) -> Result<Vec<CgroupPath>> {
    let mut paths = Vec::new();
    let memberships = memberships
        .lines()
        .map(|line| {
            let fields = line.splitn(3, ':').collect::<Vec<_>>();
            if fields.len() != 3
                || !Path::new(fields[2]).is_absolute()
                || Path::new(fields[2])
                    .components()
                    .any(|part| matches!(part, std::path::Component::ParentDir))
            {
                return Err(Error::InvalidConfiguration);
            }
            Ok(fields)
        })
        .collect::<Result<Vec<_>>>()?;
    let mut covered = HashSet::new();
    for line in mounts.lines() {
        let Some((v2, controllers, mount_root, mount_point)) = cgroup_mount(line) else {
            continue;
        };
        let cpu = v2 || controllers.contains("cpu");
        let cpuset = v2 || controllers.contains("cpuset");
        if !cpu && !cpuset {
            continue;
        }
        for (index, fields) in memberships.iter().enumerate() {
            let matches = if v2 {
                fields[1].is_empty()
            } else {
                fields[1]
                    .split(',')
                    .any(|controller| controllers.contains(controller))
            };
            if !matches {
                continue;
            }
            let root = PathBuf::from(unescape_mount(mount_point));
            let mount_root = PathBuf::from(unescape_mount(mount_root));
            let membership = PathBuf::from(fields[2]);
            if !root.is_absolute() || !mount_root.is_absolute() {
                return Err(Error::InvalidConfiguration);
            }
            // Both proc files use the calling namespace. A noncovering subtree
            // mount must not act as a fallback root for this membership.
            let Ok(relative) = membership.strip_prefix(&mount_root) else {
                continue;
            };
            if v2 {
                covered.insert((index, ""));
            }
            if cpu {
                covered.insert((index, "cpu"));
            }
            if cpuset {
                covered.insert((index, "cpuset"));
            }
            paths.push((root.join(relative), root, v2, cpu, cpuset));
        }
    }
    for (index, fields) in memberships.iter().enumerate() {
        for controller in fields[1].split(',') {
            if matches!(controller, "" | "cpu" | "cpuset")
                && !covered.contains(&(index, controller))
            {
                // Hidden applicable hierarchies are unknown, not unlimited.
                return Err(Error::InvalidConfiguration);
            }
        }
    }
    Ok(paths)
}

/// One cgroup mount from a mountinfo line: unified flag, mounted controllers,
/// hierarchy root, and mount point, with mount escapes still encoded.
fn cgroup_mount(line: &str) -> Option<(bool, HashSet<&str>, &str, &str)> {
    let (before, after) = line.split_once(" - ")?;
    let before = before.split_whitespace().collect::<Vec<_>>();
    let after = after.split_whitespace().collect::<Vec<_>>();
    if before.len() < 5 || after.len() < 3 {
        return None;
    }
    let v2 = after[0] == "cgroup2";
    if !v2 && after[0] != "cgroup" {
        return None;
    }
    Some((v2, after[2].split(',').collect(), before[3], before[4]))
}

/// Membership leaf, mount boundary, and unified flag of every visible memory
/// hierarchy. Best effort: a membership no mount covers is skipped, since a
/// memory limit only lowers defaults and its absence never fails startup.
pub(crate) fn memory_cgroup_paths(
    memberships: &str,
    mounts: &str,
) -> Vec<(PathBuf, PathBuf, bool)> {
    let mut paths = Vec::new();
    for line in mounts.lines() {
        let Some((v2, controllers, mount_root, mount_point)) = cgroup_mount(line) else {
            continue;
        };
        if !v2 && !controllers.contains("memory") {
            continue;
        }
        for membership in memberships.lines() {
            let mut fields = membership.splitn(3, ':');
            let (Some(_), Some(names), Some(path)) = (fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            let matches = if v2 {
                names.is_empty()
            } else {
                names.split(',').any(|name| name == "memory")
            };
            let path = Path::new(path);
            if !matches
                || !path.is_absolute()
                || path
                    .components()
                    .any(|part| matches!(part, std::path::Component::ParentDir))
            {
                continue;
            }
            let root = PathBuf::from(unescape_mount(mount_point));
            if let Ok(relative) = path.strip_prefix(unescape_mount(mount_root)) {
                paths.push((root.join(relative), root, v2));
            }
        }
    }
    paths
}

/// Decode proc mountinfo escapes once, leaving escaped backslashes uninterpreted.
fn unescape_mount(value: &str) -> String {
    value
        .replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
}

/// Linux affinity and cgroup parsing boundary and state-space regressions.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nic_discovery_skips_controls_and_follows_device_links() {
        let root = std::env::temp_dir().join(format!("racer-nic-discovery-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let class = root.join("class");
        fs::create_dir(&class).unwrap();
        fs::create_dir_all(root.join("nic/device")).unwrap();
        fs::write(root.join("nic/device/numa_node"), "1\n").unwrap();
        std::os::unix::fs::symlink(root.join("nic"), class.join("mlx5_00")).unwrap();
        fs::write(class.join("bonding_masters"), "bond0\n").unwrap();
        fs::create_dir(class.join("virtual")).unwrap();
        let mut nics = discover_nics(&class).unwrap();
        nics.sort_by(|a, b| a.device.cmp(&b.device));
        assert_eq!(nics.len(), 2);
        assert_eq!(nics[0].device, "mlx5_00");
        assert_eq!(nics[0].numa_node, Some(1));
        assert_eq!(nics[1].device, "virtual");
        assert_eq!(nics[1].numa_node, None);
        assert!(discover_nics(&root.join("absent")).unwrap().is_empty());
        assert!(matches!(
            discover_nics(&class.join("bonding_masters")),
            Err(Error::Io)
        ));
        fs::remove_dir_all(root).unwrap();
    }

    /// Ignore noncovering mounts and reject hidden applicable CPU controllers.
    #[test]
    fn noncovering_mounts_are_skipped_and_hidden_hierarchies_fail_closed() {
        let unrelated = "1 0 0:1 /other /unrelated rw - cgroup2 cgroup rw\n";
        let covering = "2 0 0:1 /tenant /visible\\040group rw - cgroup2 cgroup rw\n";
        let paths = cgroup_paths("0::/tenant/leaf", &format!("{unrelated}{covering}")).unwrap();
        assert_eq!(paths.len(), 1);
        assert_eq!(paths[0].0, PathBuf::from("/visible group/leaf"));
        assert!(cgroup_paths("0::/tenant/leaf", unrelated).is_err());
        assert!(cgroup_paths("0::/tenant/leaf", "").is_err());
        assert!(cgroup_paths("2:cpu:/tenant/leaf", "").is_err());
        assert!(cgroup_paths("2:cpuset:/tenant/leaf", "").is_err());
        assert!(
            cgroup_paths("2:memory:/tenant/leaf", "")
                .unwrap()
                .is_empty()
        );
        let paths = cgroup_paths("0::/", "1 0 0:1 / /visible rw - cgroup2 cgroup rw").unwrap();
        assert_eq!(paths[0].0, PathBuf::from("/visible"));
    }

    /// Resolve all applicable hierarchies and retain the tightest ancestor quota.
    #[test]
    fn cgroup_mounts_and_ancestor_quotas_are_resolved_exactly() {
        let mounts = "1 0 0:1 / /sys/fs/cgroup rw - cgroup2 cgroup rw\n\
            2 0 0:2 /tenant /cpu rw - cgroup cgroup rw,cpu,cpuacct\n\
            3 0 0:3 / /sets rw - cgroup cgroup rw,cpuset\n";
        let paths = cgroup_paths(
            "0::/tenant/leaf\n2:cpu,cpuacct:/tenant/leaf\n3:cpuset:/tenant/leaf\n",
            mounts,
        )
        .unwrap();
        assert_eq!(
            paths,
            vec![
                (
                    "/sys/fs/cgroup/tenant/leaf".into(),
                    "/sys/fs/cgroup".into(),
                    true,
                    true,
                    true
                ),
                ("/cpu/leaf".into(), "/cpu".into(), false, true, false),
                (
                    "/sets/tenant/leaf".into(),
                    "/sets".into(),
                    false,
                    false,
                    true
                ),
            ]
        );
        let mut quota = parse_v2_quota("400000 100000").unwrap();
        tighten_quota(&mut quota, parse_v1_quota("150000", "100000").unwrap());
        tighten_quota(&mut quota, parse_v2_quota("max 100000").unwrap());
        tighten_quota(&mut quota, parse_v2_quota("200000 100000").unwrap());
        assert_eq!(quota.unwrap().quota.get(), 150000);
        assert!(parse_v2_quota("0 100000").is_err());
        assert!(parse_v2_quota("max 0").is_err());
        assert!(parse_v1_quota("-2", "100000").is_err());
        assert!(cgroup_paths("0::/../escape", mounts).is_err());
    }

    /// Pin only the calling thread and restore its complete original affinity.
    #[test]
    fn actual_affinity_is_applied_on_the_calling_thread() {
        std::thread::spawn(|| {
            let allowed = current_cpus().unwrap();
            let cpu = *allowed.first().unwrap();
            pin_cpu(cpu).unwrap();
            assert_eq!(current_cpus().unwrap(), BTreeSet::from([cpu]));
            let discovered = EffectiveTopology::discover().unwrap();
            assert_eq!(discovered.cpus.len(), 1);
            assert_eq!(discovered.cpus[0].cpu, cpu);
            set_cpus(&allowed).unwrap();
            assert_eq!(current_cpus().unwrap(), allowed);
        })
        .join()
        .unwrap();
    }

    /// Accept bounded CPU ranges and reject malformed or reversed intervals.
    #[test]
    fn constrained_cpuset_ranges_are_validated() {
        for value in ["", " \n"] {
            assert_eq!(parse_cpu_list(value).unwrap(), BTreeSet::new());
        }
        assert_eq!(
            parse_cpu_list(" 3,1-3,2,0,1048575\n").unwrap(),
            BTreeSet::from([0, 1, 2, 3, 1_048_575])
        );
        assert_eq!(
            parse_cpu_list("1-3,8,10-11\n").unwrap(),
            BTreeSet::from([1, 2, 3, 8, 10, 11])
        );
        for value in [
            "4-1",
            "-1",
            "a",
            "1-2-3",
            "1048576",
            "999999999",
            "1,,2",
            "1,",
        ] {
            assert_eq!(
                parse_cpu_list(value),
                Err(Error::InvalidConfiguration),
                "{value}"
            );
        }
    }

    /// Validate both cgroup quota formats, including unlimited and overflow cases.
    #[test]
    fn quota_formats_validate_fields_and_unlimited_periods() {
        for (quota, period, expected) in [
            ("150000", "100000", Some((150000, 100000))),
            (" 1\n", " 2\n", Some((1, 2))),
            ("-1", "100000", None),
        ] {
            let v1 = parse_v1_quota(quota, period).unwrap();
            let v2 = parse_v2_quota(&format!(
                "{} {period}",
                if quota == "-1" { "max" } else { quota }
            ))
            .unwrap();
            let pair = |value: Option<CpuQuota>| value.map(|q| (q.quota.get(), q.period.get()));
            assert_eq!(pair(v1), expected);
            assert_eq!(pair(v2), expected);
        }
        for value in [
            "",
            "max",
            "1 2 3",
            "0 1",
            "-2 1",
            "1 0",
            "max 0",
            "max nope",
            "1 -1",
            "nope 1",
            "18446744073709551616 1",
            "1 18446744073709551616",
        ] {
            assert!(
                matches!(parse_v2_quota(value), Err(Error::InvalidConfiguration)),
                "{value}"
            );
        }
    }

    /// Compare quota ratios exactly even near the integer representation limit.
    #[test]
    fn quotas_compare_ratios_without_rounding_or_overflow() {
        let mut quota = None;
        for (candidate, expected) in [
            ("max 10", None),
            ("3 2", Some((3, 2))),
            ("4 3", Some((4, 3))),
            ("8 6", Some((4, 3))),
            ("max 10", Some((4, 3))),
            (
                "18446744073709551615 18446744073709551614",
                Some((u64::MAX, u64::MAX - 1)),
            ),
            (
                "18446744073709551614 18446744073709551615",
                Some((u64::MAX - 1, u64::MAX)),
            ),
            ("2 1", Some((u64::MAX - 1, u64::MAX))),
        ] {
            tighten_quota(&mut quota, parse_v2_quota(candidate).unwrap());
            assert_eq!(
                quota.map(|q| (q.quota.get(), q.period.get())),
                expected,
                "{candidate}"
            );
        }
    }

    /// Resolve namespace-relative membership and decode mount escapes only once.
    #[test]
    fn cgroup_namespace_paths_and_mount_escapes_are_resolved() {
        let mounts = "malformed\n1 0 0:1 / /ignored rw - tmpfs tmpfs rw\n\
            2 0 0:2 / /memory rw - cgroup cgroup rw,memory\n\
            3 0 0:3 /host\\040root /group\\040mount rw - cgroup2 cgroup rw\n";
        assert_eq!(
            cgroup_paths("0::/host root/leaf", mounts).unwrap(),
            vec![(
                "/group mount/leaf".into(),
                "/group mount".into(),
                true,
                true,
                true,
            )]
        );
        for membership in [
            "0::/leaf",
            "0::/",
            "malformed",
            "0::relative",
            "0::/leaf/../escape",
        ] {
            assert_eq!(
                cgroup_paths(membership, mounts),
                Err(Error::InvalidConfiguration)
            );
        }
        assert_eq!(unescape_mount(r"a\040b\011c\012d\134040"), "a b\tc\nd\\040");
    }

    /// Invalid masks must fail without changing the calling thread's affinity.
    #[test]
    fn invalid_affinity_masks_return_generic_errors_without_changing_affinity() {
        let allowed = current_cpus().unwrap();
        assert_eq!(set_cpus(&BTreeSet::new()), Err(Error::InvalidConfiguration));
        assert_eq!(pin_cpu(1_048_576), Err(Error::InvalidConfiguration));
        assert_eq!(current_cpus().unwrap(), allowed);
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tmp/racer-affinity-tests")
            .join(format!("{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A resolvable hierarchy narrows CPUs and sets the quota; an unresolvable
    /// one keeps the affinity mask with no quota instead of failing.
    #[test]
    fn unresolved_cgroup_hierarchy_falls_back_to_the_affinity_mask() {
        let root = scratch("constrain");
        fs::create_dir_all(root.join("pod/leaf")).unwrap();
        fs::write(root.join("pod/cpu.max"), "200000 100000\n").unwrap();
        fs::write(root.join("pod/leaf/cpuset.cpus.effective"), "1-2\n").unwrap();
        let mounts = format!("1 0 0:1 / {} rw - cgroup2 cgroup rw\n", root.display());
        let allowed = BTreeSet::from([0, 1, 2, 3]);
        let (cpus, quota) = constrain(
            allowed.clone(),
            Ok("0::/pod/leaf\n".into()),
            Ok(mounts.clone()),
        );
        assert_eq!(cpus, BTreeSet::from([1, 2]));
        assert_eq!(quota.map(|q| q.quota.get()), Some(200000));
        for (memberships, mounts) in [
            // A hidden cpu hierarchy, a missing leaf, and unreadable files.
            (Ok("2:cpu:/pod/leaf\n".into()), Ok(mounts.clone())),
            (Ok("0::/pod/absent\n".into()), Ok(mounts.clone())),
            (Err(Error::Io), Ok(mounts.clone())),
            (Ok("0::/pod/leaf\n".into()), Err(Error::Io)),
        ] {
            let (cpus, quota) = constrain(allowed.clone(), memberships, mounts);
            assert_eq!(cpus, allowed);
            assert!(quota.is_none());
        }
        fs::remove_dir_all(root).unwrap();
    }

    /// Readable topology is used as is; any unreadable ID makes every CPU its
    /// own core; a missing CPU directory is still an error.
    #[test]
    fn unreadable_core_ids_treat_each_cpu_as_its_own_core() {
        let root = scratch("topology");
        for cpu in 0..4 {
            let topology = root.join(format!("cpu{cpu}/topology"));
            fs::create_dir_all(&topology).unwrap();
            fs::create_dir_all(root.join(format!("cpu{cpu}/node{}", cpu / 2))).unwrap();
            fs::write(topology.join("physical_package_id"), "1\n").unwrap();
            fs::write(topology.join("core_id"), format!("{}\n", cpu % 2)).unwrap();
        }
        let ids = |cpus: Vec<CpuLocation>| {
            cpus.into_iter()
                .map(|c| (c.cpu, c.package, c.core, c.numa_node))
                .collect::<Vec<_>>()
        };
        let all = BTreeSet::from([0, 1, 2, 3]);
        assert_eq!(
            ids(cpu_locations(&root, all.clone()).unwrap()),
            vec![
                (0, 1, 0, Some(0)),
                (1, 1, 1, Some(0)),
                (2, 1, 0, Some(1)),
                (3, 1, 1, Some(1))
            ]
        );
        fs::remove_file(root.join("cpu3/topology/core_id")).unwrap();
        assert_eq!(
            ids(cpu_locations(&root, all.clone()).unwrap()),
            vec![
                (0, 0, 0, Some(0)),
                (1, 0, 1, Some(0)),
                (2, 0, 2, Some(1)),
                (3, 0, 3, Some(1))
            ]
        );
        fs::write(root.join("cpu0/topology/physical_package_id"), "x\n").unwrap();
        assert_eq!(
            cpu_locations(&root, BTreeSet::from([0])).unwrap()[0].core,
            0
        );
        assert_eq!(
            cpu_locations(&root, BTreeSet::from([9])).err(),
            Some(Error::Io)
        );
        fs::remove_dir_all(root).unwrap();
    }

    /// Memory hierarchies resolve on v1 and v2 mounts; uncovered, relative, or
    /// escaping memberships are skipped rather than failing.
    #[test]
    fn memory_cgroup_paths_are_best_effort() {
        let mounts = "1 0 0:1 / /sys/fs/cgroup rw - cgroup2 cgroup rw\n\
            2 0 0:2 /tenant /mem rw - cgroup cgroup rw,memory\n\
            3 0 0:3 / /cpu rw - cgroup cgroup rw,cpu\n";
        assert_eq!(
            memory_cgroup_paths(
                "0::/tenant/leaf\n4:memory:/tenant/leaf\n3:cpu:/tenant/leaf\n",
                mounts
            ),
            vec![
                (
                    "/sys/fs/cgroup/tenant/leaf".into(),
                    "/sys/fs/cgroup".into(),
                    true
                ),
                ("/mem/leaf".into(), "/mem".into(), false),
            ]
        );
        assert!(memory_cgroup_paths("4:memory:/other\n", mounts).is_empty());
        for membership in ["0::relative", "0::/a/../b", "malformed", ""] {
            assert!(
                memory_cgroup_paths(membership, mounts).is_empty(),
                "{membership}"
            );
        }
        assert!(memory_cgroup_paths("0::/a\n", "").is_empty());
    }
}
