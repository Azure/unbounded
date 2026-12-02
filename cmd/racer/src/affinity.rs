//! Linux CPU, cgroup, NUMA, and NIC discovery and calling-thread affinity.
//! Placement policy belongs to the caller, not the runtime. Thread affinity
//! itself is `racer_io::pin`.
pub use racer_io::pin::{current_cpus, set_cpus};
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
/// does not report it. Threads restricted to one node's CPUs get a stable answer.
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

/// One lane and its NUMA-local shared helper execution placement.
pub struct Placement {
    /// CPU that owns the lane's local graph.
    pub lane: CpuLocation,

    /// CPU shared by the lane's helper service.
    pub helper: CpuLocation,

    /// Optional caller-filtered local device hint.
    pub nic: Option<NicLocality>,
}

/// Place roughly two lanes per helper within effective CPU and thread budgets.
/// Device filtering and lane identity limits remain caller policy.
pub fn place(
    topology: EffectiveTopology,
    max_threads: usize,
    max_lanes: usize,
    allow_smt: bool,
) -> Result<Vec<Placement>> {
    if max_threads < 2 || topology.cpus.is_empty() {
        return Err(Error::InvalidConfiguration);
    }
    // Fractional CPU capacity still permits two roles sharing one allowed CPU.
    let quota = topology.quota.map(|quota| {
        usize::try_from(quota.quota.get() / quota.period.get())
            .unwrap_or(usize::MAX)
            .max(1)
    });
    let mut cpus = topology.cpus;
    cpus.sort_by_key(|cpu| cpu.cpu);
    if cpus.windows(2).any(|pair| pair[0].cpu == pair[1].cpu) {
        return Err(Error::InvalidConfiguration);
    }
    if !allow_smt {
        let mut cores = HashSet::new();
        cpus.retain(|cpu| cores.insert((cpu.package, cpu.core)));
    }
    let mut nics = topology.nics;
    nics.sort_by(|a, b| a.device.cmp(&b.device));
    nics.retain(|nic| nic.numa_node.is_some());
    let capacity = quota.unwrap_or(cpus.len()).min(cpus.len());
    let mut remaining = max_threads;
    let mut available = capacity;
    let mut nodes = BTreeMap::<_, Vec<_>>::new();
    for cpu in cpus {
        nodes.entry(cpu.numa_node).or_default().push(cpu);
    }
    let mut nodes = nodes.into_iter().collect::<Vec<_>>();
    nodes.sort_by_key(|(node, _)| (!nics.iter().any(|nic| nic.numa_node == *node), *node));
    let mut pairs = Vec::new();
    for (node, local) in nodes {
        if remaining < 2 || available == 0 {
            break;
        }
        // Prefer physical-core diversity among lanes even with SMT enabled.
        let mut cores = HashSet::new();
        let mut ordered = local
            .into_iter()
            .map(|cpu| (!cores.insert((cpu.package, cpu.core)), cpu))
            .collect::<Vec<_>>();
        ordered.sort_by_key(|(sibling, cpu)| (*sibling, cpu.cpu));
        let mut local = ordered.into_iter().map(|(_, cpu)| cpu).collect::<Vec<_>>();
        let count = local.len().min(remaining).min(available);
        local.truncate(count);
        // Nearest integral 2:1 split spends both remainder cores for n%3=2.
        let helper_count = ((count + 1) / 3).max(1);
        let lane_count = count.saturating_sub(helper_count).max(1);
        let helpers = if count == 1 {
            &local[..]
        } else {
            &local[lane_count..]
        };
        let nic = nics.iter().find(|nic| nic.numa_node == node).cloned();
        for (index, lane) in local[..lane_count].iter().enumerate() {
            if pairs.len() >= max_lanes {
                break;
            }
            pairs.push(Placement {
                lane: lane.clone(),
                helper: helpers[index % helpers.len()].clone(),
                nic: nic.clone(),
            });
        }
        remaining -= count.max(2);
        available -= count;
    }
    Ok(pairs)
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

/// Exact roles without sharing CPUs, spread over NIC-local NUMA nodes (the
/// first node when no NIC locality is known, then further nodes in preference
/// order while the roles do not fit) in proportion to each node's eligible CPUs. Every lane's helper is on the lane's node.
/// No CPU is reserved for the RDMA owner; the caller runs it on the CPUs of
/// the first helper's NUMA node.
pub fn place_exact(
    mut topology: EffectiveTopology,
    max_threads: usize,
    lanes: usize,
    helpers: usize,
    allow_smt: bool,
) -> std::result::Result<Vec<Placement>, PlacementError> {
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
    if helpers > lanes {
        return fail(format!(
            "crypto_helpers={helpers} exceeds io_workers={lanes}; every helper needs a lane"
        ));
    }
    if total > max_threads {
        return fail(format!(
            "io_workers={lanes} + crypto_helpers={helpers} = {total} exceeds the worker thread \
             budget {max_threads} (max_threads minus the RDMA owner when RDMA is enabled)"
        ));
    }
    if let Some(q) = topology.quota
        && u128::from(q.quota.get()) / u128::from(q.period.get()) < total as u128
    {
        return fail(format!(
            "{total} Racer threads exceed the cgroup CPU quota {}/{} ({} whole CPUs)",
            q.quota,
            q.period,
            u128::from(q.quota.get()) / u128::from(q.period.get())
        ));
    }
    topology.cpus.sort_by_key(|cpu| cpu.cpu);
    if let Some(pair) = topology
        .cpus
        .windows(2)
        .find(|pair| pair[0].cpu == pair[1].cpu)
    {
        return fail(format!(
            "CPU {} is listed twice in the topology",
            pair[0].cpu
        ));
    }
    let visible = topology.cpus.len();
    if !allow_smt {
        let mut cores = HashSet::new();
        topology
            .cpus
            .retain(|cpu| cores.insert((cpu.package, cpu.core)));
    }
    topology.nics.sort_by(|a, b| a.device.cmp(&b.device));
    topology.nics.retain(|nic| nic.numa_node.is_some());
    let mut nodes = BTreeMap::<_, Vec<_>>::new();
    for cpu in topology.cpus {
        nodes.entry(cpu.numa_node).or_default().push(cpu);
    }
    if nodes.contains_key(&None) {
        return fail(
            "NUMA node of some usable CPUs is unknown; exact placement needs NUMA locality".into(),
        );
    }
    let has_nic = |node: &Option<usize>| topology.nics.iter().any(|nic| nic.numa_node == *node);
    let mut nodes = nodes.into_iter().collect::<Vec<_>>();
    nodes.sort_by_key(|(node, _)| (!has_nic(node), *node));
    let eligible = nodes.iter().map(|(_, local)| local.len()).sum::<usize>();
    let per_node = nodes
        .iter()
        .map(|(node, local)| format!("node{}={}", node.unwrap_or_default(), local.len()))
        .collect::<Vec<_>>()
        .join(" ");
    // Spread over every NIC-local node (the first node when no NIC locality is
    // known), then add further nodes in preference order until the roles fit.
    let mut chosen = nodes
        .iter()
        .filter(|(node, _)| has_nic(node))
        .count()
        .max(1);
    while chosen < nodes.len()
        && nodes[..chosen].iter().map(|(_, l)| l.len()).sum::<usize>() < total
    {
        chosen += 1;
    }
    let nodes = nodes.into_iter().take(chosen).collect::<Vec<_>>();
    let capacity = nodes
        .iter()
        .map(|(_, local)| local.len())
        .collect::<Vec<_>>();
    let Some(split) = split_exact(&capacity, lanes, helpers) else {
        return fail(format!(
            "io_workers={lanes} + crypto_helpers={helpers} = {total} do not fit on distinct CPUs \
             with each helper NUMA-local to its lanes: {eligible} of {visible} usable CPUs are \
             eligible (RACER_ALLOW_SMT={allow_smt}); eligible CPUs per node: {}",
            per_node
        ));
    };
    let mut placements = Vec::with_capacity(lanes);
    for ((node, local), (node_lanes, node_helpers)) in nodes.into_iter().zip(split) {
        if node_lanes == 0 {
            continue;
        }
        let mut cores = HashSet::new();
        let mut ordered = local
            .into_iter()
            .map(|cpu| (!cores.insert((cpu.package, cpu.core)), cpu))
            .collect::<Vec<_>>();
        ordered.sort_by_key(|(sibling, cpu)| (*sibling, cpu.cpu));
        let local = ordered.into_iter().map(|(_, cpu)| cpu).collect::<Vec<_>>();
        let nic = topology.nics.iter().find(|nic| nic.numa_node == node);
        placements.extend((0..node_lanes).map(|index| Placement {
            lane: local[index].clone(),
            helper: local[node_lanes + index % node_helpers].clone(),
            nic: nic.cloned(),
        }));
    }
    Ok(placements)
}

/// Split lanes and helpers over nodes with the given CPU capacities, roughly in
/// proportion to capacity. Each node with lanes gets 1..=lanes helpers and no
/// more roles than CPUs. None when no such split exists.
fn split_exact(capacity: &[usize], lanes: usize, helpers: usize) -> Option<Vec<(usize, usize)>> {
    let mut split = vec![(0usize, 0usize); capacity.len()];
    // Helpers first: each needs one CPU plus at least one lane CPU.
    for _ in 0..helpers {
        let node = (0..capacity.len())
            .filter(|&n| 2 * (split[n].1 + 1) <= capacity[n])
            .min_by_key(|&n| ((split[n].1 + 1) * 1_000_000 / capacity[n], n))?;
        split[node].1 += 1;
    }
    // Every helper's node needs at least as many lanes as helpers.
    for entry in &mut split {
        entry.0 = entry.1;
    }
    for _ in 0..lanes - helpers {
        let node = (0..capacity.len())
            .filter(|&n| split[n].1 > 0 && split[n].0 + split[n].1 < capacity[n])
            .min_by_key(|&n| ((split[n].0 + split[n].1 + 1) * 1_000_000 / capacity[n], n))?;
        split[node].0 += 1;
    }
    Some(split)
}

/// Placement regressions independent of application worker IDs and rails.
#[cfg(test)]
mod placement_tests {
    use super::*;

    /// Nearest integral 2:1 assignment uses every eligible core and keeps helpers local.
    #[test]
    fn one_through_nine_fill_eligible_cores_with_local_shared_crypto() {
        for (cores, lanes, helpers) in [
            (1, 1, 1),
            (2, 1, 1),
            (3, 2, 1),
            (4, 3, 1),
            (5, 3, 2),
            (6, 4, 2),
            (7, 5, 2),
            (8, 5, 3),
            (9, 6, 3),
        ] {
            for smt in [false, true] {
                let topology = EffectiveTopology {
                    cpus: (0..cores)
                        .map(|cpu| CpuLocation {
                            cpu,
                            package: 0,
                            core: cpu,
                            numa_node: Some(0),
                        })
                        .collect(),
                    quota: None,
                    nics: vec![],
                };
                let plan = place(topology, usize::MAX, usize::MAX, smt).unwrap();
                assert_eq!(plan.len(), lanes, "cores={cores}, smt={smt}");
                assert_eq!(
                    plan.iter()
                        .map(|p| p.helper.cpu)
                        .collect::<BTreeSet<_>>()
                        .len(),
                    helpers
                );
                let assigned = plan
                    .iter()
                    .flat_map(|p| [p.lane.cpu, p.helper.cpu])
                    .collect::<BTreeSet<_>>();
                assert_eq!(assigned, (0..cores).collect());
                assert!(plan.iter().all(|p| p.lane.numa_node == p.helper.numa_node));
                if cores > 1 {
                    assert!(plan.iter().all(|p| p.lane.cpu != p.helper.cpu));
                }
            }
        }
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

    /// Two packages, one NUMA node each, `cores` cores per package, SMT pairs
    /// numbered like Linux (sibling = cpu + 2 * cores), NICs on both nodes.
    fn two_socket(cores: usize) -> EffectiveTopology {
        EffectiveTopology {
            cpus: (0..4 * cores)
                .map(|cpu| {
                    let package = (cpu % (2 * cores)) / cores;
                    CpuLocation {
                        cpu,
                        package,
                        core: cpu % cores,
                        numa_node: Some(package),
                    }
                })
                .collect(),
            quota: None,
            nics: (0..2)
                .map(|node| NicLocality {
                    device: format!("mlx5_{node}"),
                    numa_node: Some(node),
                })
                .collect(),
        }
    }

    fn check_exact(plan: &[Placement], lanes: usize, helpers: usize) {
        assert_eq!(plan.len(), lanes);
        let cpus = plan
            .iter()
            .flat_map(|p| [p.lane.cpu, p.helper.cpu])
            .collect::<BTreeSet<_>>();
        assert_eq!(cpus.len(), lanes + helpers, "roles share CPUs");
        let lane_cpus = plan.iter().map(|p| p.lane.cpu).collect::<BTreeSet<_>>();
        let helper_cpus = plan.iter().map(|p| p.helper.cpu).collect::<BTreeSet<_>>();
        assert!(lane_cpus.is_disjoint(&helper_cpus));
        for p in plan {
            assert_eq!(p.lane.numa_node, p.helper.numa_node);
            assert_eq!(p.nic.as_ref().unwrap().numa_node, p.lane.numa_node);
        }
    }

    /// Explicit counts larger than one node spread proportionally over both
    /// NIC-local nodes, with SMT on (64/64 of 256) and off (63/63 of 128).
    #[test]
    fn exact_counts_spread_over_two_numa_nodes() {
        for (smt, lanes, helpers) in [
            (true, 64, 64),
            (false, 63, 63),
            (true, 170, 85),
            (false, 64, 64),
        ] {
            let plan = place_exact(two_socket(64), 255, lanes, helpers, smt).unwrap();
            check_exact(&plan, lanes, helpers);
            let on = |node| {
                plan.iter()
                    .filter(|p| p.lane.numa_node == Some(node))
                    .count()
            };
            assert!(
                on(0).abs_diff(on(1)) <= 1,
                "smt={smt}: {} vs {}",
                on(0),
                on(1)
            );
            if !smt {
                // Lanes stay on distinct physical cores when SMT is disallowed.
                let cores = plan
                    .iter()
                    .flat_map(|p| [&p.lane, &p.helper])
                    .map(|c| (c.package, c.core))
                    .collect::<BTreeSet<_>>();
                assert_eq!(cores.len(), lanes + helpers);
            }
        }
        // Small counts still use both rail nodes.
        let plan = place_exact(two_socket(64), 255, 4, 2, false).unwrap();
        check_exact(&plan, 4, 2);
        assert_eq!(
            plan.iter().filter(|p| p.lane.numa_node == Some(1)).count(),
            2
        );
    }

    /// Failures name the constraint that does not fit.
    #[test]
    fn exact_failures_explain_what_does_not_fit() {
        let message = |lanes, helpers, threads, smt| {
            place_exact(two_socket(64), threads, lanes, helpers, smt)
                .err()
                .unwrap()
                .to_string()
        };
        assert!(message(65, 65, 255, false).contains("eligible CPUs per node: node0=64 node1=64"));
        assert!(message(65, 65, 255, false).contains("RACER_ALLOW_SMT=false"));
        assert!(message(64, 64, 100, true).contains("thread budget 100"));
        assert!(message(4, 5, 100, true).contains("exceeds io_workers"));
        assert!(message(0, 1, 100, true).contains("at least 1"));
        // A 3-CPU node holds at most one helper; the rest go elsewhere.
        assert_eq!(split_exact(&[3, 64], 10, 5), Some(vec![(0, 0), (10, 5)]));
        assert_eq!(split_exact(&[3, 64], 33, 33), Some(vec![(1, 1), (32, 32)]));
        assert_eq!(split_exact(&[3, 3], 2, 2), Some(vec![(1, 1), (1, 1)]));
        assert_eq!(split_exact(&[3, 3], 3, 2), Some(vec![(2, 1), (1, 1)]));
        assert_eq!(split_exact(&[3, 3], 3, 3), None);
    }

    /// Caller identity limits do not overflow, and malformed CPU sets fail before placement.
    #[test]
    fn lane_caps_and_invalid_topology_are_explicit() {
        let hardware = EffectiveTopology {
            cpus: (0..9)
                .map(|cpu| CpuLocation {
                    cpu,
                    package: 0,
                    core: cpu,
                    numa_node: Some(0),
                })
                .collect(),
            quota: None,
            nics: vec![],
        };
        for cap in 0..8 {
            assert_eq!(
                place(hardware.clone(), 9, cap, false).unwrap().len(),
                cap.min(6)
            );
        }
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

    /// Restrict only the calling thread and restore its complete original affinity.
    #[test]
    fn actual_affinity_is_applied_on_the_calling_thread() {
        std::thread::spawn(|| {
            let allowed = current_cpus().unwrap();
            let cpu = *allowed.first().unwrap();
            set_cpus(&BTreeSet::from([cpu])).unwrap();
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
        assert_eq!(
            set_cpus(&BTreeSet::from([1_048_576])),
            Err(Error::InvalidConfiguration)
        );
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
