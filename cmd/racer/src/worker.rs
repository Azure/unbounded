//! Stable local page-to-worker dispatch, independent of cluster placement.
//!
//! Construct worker-local service graphs on their selected threads. Rc-owned graphs
//! must never cross threads; only bounded commands and completion-safe leases do.
//! Drain flights before changing the worker map; no live remapping is implied.
//!
//! Each worker is an I/O shard. The I/O thread owns the service graph,
//! flights, storage shard, and admission. Page AEAD runs on crypto helpers of a
//! per-NUMA-node share through bounded owned job/completion messages. Helpers are
//! identical workers: any helper runs any lane's jobs, so helper count is
//! independent of I/O lane count. Buffers and key leases stay owned until
//! completion even after cancellation. Queue wakeups and completion capacity
//! must permit progress when I/O and helper threads share one CPU.

use crate::admission::AdmissionPolicy;
use crate::affinity::CpuLocation;
use crate::affinity::EffectiveTopology;
use crate::affinity::NicLocality;
#[cfg(test)]
use crate::affinity::current_cpus;
use crate::config::Config;
use crate::config::Limits;
use crate::error::Error;
use crate::error::Operation;
use crate::error::Result;
use crate::lifecycle::Factory;
use crate::lifecycle::FailureReporter;
use crate::lifecycle::Group;
use crate::lifecycle::Helper;
use crate::lifecycle::Lane;
use crate::lifecycle::Plan;
use crate::lifecycle::Service;
use crate::lifecycle::drive_local_with;
use crate::model::RequestId;
use crate::model::WorkerId;
use crate::runtime::Reactor;
use crate::runtime::RequestScope;
use crate::security;
use crate::security::CryptoClient;
use crate::security::CryptoPort;
use crate::security::IoCryptoPort;
use racer_wire::control::RailMapping;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
#[cfg(test)]
use std::num::NonZeroUsize;
#[cfg(test)]
use std::ops::Deref;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::Mutex;
use std::task::Context;
use std::task::Poll;
use std::task::Waker;
use std::time::Duration;
#[cfg(test)]
use std::time::Instant;

#[cfg(test)]
use crate::lifecycle::IDLE_WAIT;
use crate::lifecycle::WORK_BUDGET;
/// An allowed CPU that no lane or helper in `pairs` runs on, so the RDMA
/// owner's grant and completion work does not queue behind a busy worker.
/// Prefers a physical core no worker uses (not an SMT sibling of one), then
/// the first helper's NUMA node, then the lowest CPU. `None` when every
/// allowed CPU is taken.
fn spare_cpu(cpus: &[CpuLocation], pairs: &[WorkerPair]) -> Option<CpuLocation> {
    let used: HashSet<usize> = pairs
        .iter()
        .flat_map(|pair| [pair.io.cpu, pair.crypto.cpu])
        .collect();
    let cores: HashSet<(usize, usize)> = pairs
        .iter()
        .flat_map(|pair| [&pair.io, &pair.crypto])
        .map(|location| (location.package, location.core))
        .collect();
    let anchor = pairs.first().map(|pair| pair.crypto.numa_node);
    cpus.iter()
        .filter(|location| !used.contains(&location.cpu))
        .min_by_key(|location| {
            (
                cores.contains(&(location.package, location.core)),
                anchor.is_some_and(|node| node != location.numa_node),
                location.cpu,
            )
        })
        .cloned()
}
/// One I/O shard and its crypto execution placement. Equal crypto CPU IDs identify
/// the same execution thread. NIC locality never overrides the end-to-end rail.
#[derive(Clone, Debug)]
pub struct WorkerPair {
    pub worker: WorkerId,
    pub io: CpuLocation,
    pub crypto: CpuLocation,
    pub nic: Option<NicLocality>,
}
/// NUMA-local roughly 2:1 I/O/crypto placement, bounded by CPU and thread budgets.
pub struct AffinityPlan {
    pub pairs: Vec<WorkerPair>,
    /// Includes the caller. Owned startup reserves an additional coordinator slot.
    pub max_threads: usize,
    /// Allowed CPU no lane or helper uses, for the RDMA owner thread.
    pub owner_cpu: Option<CpuLocation>,
}
#[cfg(test)]
fn pair_count(max_threads: usize, topology: &EffectiveTopology) -> Result<usize> {
    pair_count_with_policy(max_threads, topology, false)
}
#[cfg(test)]
fn pair_count_with_policy(
    max_threads: usize,
    topology: &EffectiveTopology,
    allow_smt: bool,
) -> Result<usize> {
    Ok(
        AffinityPlan::place_with_policy(max_threads, topology.clone(), &[], allow_smt)?
            .pairs
            .len(),
    )
}
impl AffinityPlan {
    /// Honor allowed CPUs, quotas, and the total thread cap.
    pub fn discover(config: &Config) -> Result<Self> {
        Self::from_topology(
            config,
            EffectiveTopology::discover().map_err(Error::from)?,
            &[],
        )
    }
    /// Plan from discovered constraints and accepted rails. NIC/NUMA compatibility
    /// never changes membership or page-to-rail selection; unavailable hardware
    /// preserves HTTP fallback. No extra control/diagnostic threads are created.
    /// With RDMA enabled, one thread of `max_threads` is kept for the RDMA
    /// owner, which runs outside the worker group.
    pub fn from_topology(
        config: &Config,
        topology: EffectiveTopology,
        rails: &[RailMapping],
    ) -> Result<Self> {
        let max_threads = config
            .max_threads
            .checked_sub(usize::from(config.enable_rdma))
            .ok_or(Error::InvalidConfiguration)?;
        let cpus = topology.cpus.clone();
        let mut plan = Self::place_configured(config, max_threads, topology, rails)?;
        if config.enable_rdma {
            plan.owner_cpu = spare_cpu(&cpus, &plan.pairs);
        }
        Ok(plan)
    }
    /// CPU for the RDMA owner thread: a spare from planning when one exists,
    /// else the first crypto helper's CPU.
    pub fn owner_cpu(&self) -> Option<usize> {
        self.owner_cpu
            .as_ref()
            .or_else(|| self.pairs.first().map(|pair| &pair.crypto))
            .map(|location| location.cpu)
    }
    fn place_configured(
        config: &Config,
        max_threads: usize,
        mut topology: EffectiveTopology,
        rails: &[RailMapping],
    ) -> Result<Self> {
        if let (Some(io), Some(helpers)) = (config.io_workers, config.crypto_helpers) {
            topology.nics.retain(|nic| {
                nic.numa_node.is_some()
                    && (rails.is_empty()
                        || rails.iter().any(|rail| rail.numa_node == nic.numa_node))
            });
            let pairs =
                crate::affinity::place_exact(topology, max_threads, io, helpers, config.allow_smt)
                    .map_err(|error| {
                        eprintln!("racer: affinity placement failed: {error}");
                        Error::InvalidConfiguration
                    })?
                    .into_iter()
                    .enumerate()
                    .map(|(index, placement)| {
                        Ok(WorkerPair {
                            worker: WorkerId(
                                u16::try_from(index).map_err(|_| Error::InvalidConfiguration)?,
                            ),
                            io: placement.lane,
                            crypto: placement.helper,
                            nic: placement.nic,
                        })
                    })
                    .collect::<Result<_>>()?;
            return Ok(Self {
                pairs,
                max_threads,
                owner_cpu: None,
            });
        }
        Self::place_with_policy(max_threads, topology, rails, config.allow_smt)
    }
    #[cfg(test)]
    fn place(
        max_threads: usize,
        topology: EffectiveTopology,
        rails: &[RailMapping],
    ) -> Result<Self> {
        Self::place_with_policy(max_threads, topology, rails, false)
    }
    fn place_with_policy(
        max_threads: usize,
        mut topology: EffectiveTopology,
        rails: &[RailMapping],
        allow_smt: bool,
    ) -> Result<Self> {
        // NUMA compatibility is a hint, not proof of physical RDMA eligibility.
        topology.nics.retain(|nic| {
            nic.numa_node.is_some()
                && (rails.is_empty() || rails.iter().any(|rail| rail.numa_node == nic.numa_node))
        });
        let pairs =
            crate::affinity::place(topology, max_threads, usize::from(u16::MAX) + 1, allow_smt)?
                .into_iter()
                .enumerate()
                .map(|(index, placement)| WorkerPair {
                    worker: WorkerId(index as u16),
                    io: placement.lane,
                    crypto: placement.helper,
                    nic: placement.nic,
                })
                .collect();
        Ok(Self {
            pairs,
            max_threads,
            owner_cpu: None,
        })
    }
    /// Per-lane key of the helpers that may run each other's crypto jobs: the
    /// crypto NUMA node, so stolen work never crosses a known NUMA boundary.
    pub fn crypto_share_keys(&self) -> Vec<Option<usize>> {
        self.pairs
            .iter()
            .map(|pair| pair.crypto.numa_node)
            .collect()
    }
    /// Each lane owns one I/O CPU's helper budget. Its pool can use the planned
    /// I/O CPUs on that NUMA node, never crypto-only, spare, or host-online-only
    /// CPUs. Without NUMA information, stay on the lane's own CPU.
    fn iowq_configs(&self) -> Result<Vec<racer_io::ring::IowqConfig>> {
        (0..self.pairs.len())
            .map(|lane| self.iowq_config(lane))
            .collect()
    }
    /// Also used before enrollment: lane zero runs on the bootstrap caller, so
    /// its existing helpers must already have this policy when workers start.
    pub(crate) fn iowq_config(&self, lane: usize) -> Result<racer_io::ring::IowqConfig> {
        let pair = self.pairs.get(lane).ok_or(Error::InvalidConfiguration)?;
        let cpus = self
            .pairs
            .iter()
            .filter(|other| {
                other.io.cpu == pair.io.cpu
                    || pair.io.numa_node.is_some() && other.io.numa_node == pair.io.numa_node
            })
            .map(|other| other.io.cpu)
            .collect();
        racer_io::ring::IowqConfig::new(1, cpus).map_err(Into::into)
    }
    /// Deterministic execution groups ordered by crypto CPU, then pair index.
    pub fn crypto_groups(&self) -> Vec<Vec<usize>> {
        let mut groups = BTreeMap::<usize, Vec<usize>>::new();
        for (index, pair) in self.pairs.iter().enumerate() {
            groups.entry(pair.crypto.cpu).or_default().push(index);
        }
        groups.into_values().collect()
    }
    /// Lanes served by each helper thread, in `crypto_groups` order. Helpers
    /// are identical workers of one NUMA share, so each serves every lane of
    /// its share even when only some lanes run on its crypto CPU.
    pub fn crypto_helper_lanes(&self) -> Vec<Vec<usize>> {
        let mut by_node = BTreeMap::<Option<usize>, Vec<usize>>::new();
        for (index, pair) in self.pairs.iter().enumerate() {
            by_node
                .entry(pair.crypto.numa_node)
                .or_default()
                .push(index);
        }
        self.crypto_groups()
            .into_iter()
            .map(|group| {
                let node = self.pairs[group[0]].crypto.numa_node;
                by_node[&node].clone()
            })
            .collect()
    }
    /// Representative worker lane and served lanes for each helper thread, in
    /// `crypto_groups` order. The representative lane selects test placement
    /// metadata; it does not restrict which lanes the helper may run.
    pub fn crypto_helpers(&self) -> Vec<(usize, Vec<usize>)> {
        self.crypto_groups()
            .into_iter()
            .zip(self.crypto_helper_lanes())
            .map(|(group, lanes)| (group[0], lanes))
            .collect()
    }
    /// Drop unfunded shards and rebalance surviving local groups without adding
    /// threads or moving an assignment across a known NUMA boundary.
    pub(crate) fn reduce_workers(&mut self, count: usize) {
        self.pairs.truncate(count);
        let mut nodes = BTreeMap::<_, Vec<usize>>::new();
        for (index, pair) in self.pairs.iter().enumerate() {
            nodes.entry(pair.io.numa_node).or_default().push(index);
        }
        for indices in nodes.into_values() {
            let mut crypto = BTreeMap::new();
            for &index in &indices {
                let cpu = &self.pairs[index].crypto;
                crypto.entry(cpu.cpu).or_insert_with(|| cpu.clone());
            }
            let crypto = crypto
                .into_values()
                .take(indices.len().div_ceil(2))
                .collect::<Vec<_>>();
            for (offset, index) in indices.into_iter().enumerate() {
                self.pairs[index].crypto = crypto[offset % crypto.len()].clone();
            }
        }
    }
}

/// Constructed on I/O; never move the local graph to the crypto thread.
/// ```compile_fail
/// use racer::worker::WorkerRuntime;
/// fn require_send<T: Send>() {}
/// require_send::<WorkerRuntime>();
/// ```
pub struct WorkerRuntime {
    pub reactor: Rc<Reactor>,
    pub admission: Rc<flow_control::Quotas<AdmissionPolicy>>,
    pub crypto: Rc<CryptoClient>,
}
/// Send endpoint is moved before construction on the crypto thread. No I/O
/// reactor, admission authority, or worker-local Rc can be supplied to the engine.
pub use crate::security::CryptoRuntime;

/// Rc-backed factories cannot cross the startup boundary:
/// ```compile_fail
/// use std::rc::Rc;
/// use racer::{error::Result, runtime::RequestScope};
/// use racer::lifecycle::{Factory, Service};
/// struct LocalFactory(Rc<()>);
/// impl Factory<RequestScope> for LocalFactory {
///     fn build_lane(&self, _: usize) -> Result<Box<dyn Service<RequestScope>>> { todo!() }
/// }
/// ```
pub struct WorkerGroup {
    plan: AffinityPlan,
    runtime: Group<RequestScope>,
    generation: u64,
    ctx: racer_io::WorkerCtx,
    observe_signal: bool,
}

#[cfg(test)]
trait FaultRecipe: Sync {
    /// Per-worker limits. Application factories should return their validated
    /// configuration limits here; defaults allow bounded maximum-page progress.
    /// No Config is available to WorkerGroup::new, so this is the composition hook.
    fn limits(&self) -> Limits {
        let n = |value| NonZeroUsize::new(value).expect("positive default");
        Limits {
            plaintext_bytes: n(32 * 1024 * 1024),
            ciphertext_bytes: n(32 * 1024 * 1024),
            dirty_bytes: n(32 * 1024 * 1024),
            registered_bytes: n(32 * 1024 * 1024),
            request_context_bytes: n(4 * 1024 * 1024),
            flights: n(64),
            waiters_per_flight: n(64),
            queue_entries: n(64),
            connections_per_neighbor: n(2),
            client_connections: n(128),
            peer_connections: n(128),
            outbound_connections: n(128),
            range_window_pages: n(2),
            header_bytes: n(32768),
            placement_cache_bytes: n(128 * crate::topology::RANKING_BYTES),
            path_cache_bytes: n(8 * 1024 * 1024),
            active_path_searches: n(8),
            cached_paths: n(128),
            retained_snapshots: n(2),
            metadata_entries: n(1024),
            relay_transfers: n(16),
        }
    }
    fn build(
        &self,
        worker: WorkerId,
        runtime: WorkerRuntime,
    ) -> Result<Box<dyn Service<RequestScope>>>;
    fn build_crypto(
        &self,
        worker: WorkerId,
        runtime: CryptoRuntime,
    ) -> Result<Box<dyn Service<RequestScope>>>;
}

impl WorkerGroup {
    pub fn new(plan: AffinityPlan, ctx: racer_io::WorkerCtx) -> Self {
        Self {
            runtime: Group::new(runtime_plan(&plan)),
            plan,
            generation: 0,
            ctx,
            observe_signal: false,
        }
    }
    /// Stop cleanly (not as an error) when the process stop signal is raised.
    pub fn observe_stop_signal(&mut self) {
        self.observe_signal = true;
    }
    /// Why the last run stopped without failing, if it did.
    pub fn stop_reason(&self) -> Option<crate::lifecycle::StopReason> {
        self.runtime.stop_reason()
    }
    /// Driver-controlled adapter over the same scoped execution used by `run`.
    /// The coordinator becomes the first I/O worker, not an extra helper thread.
    /// The external driver still requires one slot in the whole-process budget.
    pub fn start(
        &mut self,
        factory: Arc<dyn Factory<RequestScope> + Send>,
        scope: &RequestScope,
    ) -> Result<()> {
        self.prepare(false)?;
        self.runtime.start(factory, scope)
    }
    pub fn run(&mut self, factory: &dyn Factory<RequestScope>) -> Result<()> {
        self.run_with_startup(factory, Some(LIFECYCLE_TIMEOUT))
    }
    /// Like `run`, with an explicit budget for service startup only; `None`
    /// waits until stopped.
    ///
    /// Managed startup waits on cluster election and the first publication, so
    /// it has no startup deadline and ends only by success or stop. Services bound their own
    /// I/O and control turns; teardown keeps the fixed lifecycle budget.
    pub fn run_with_startup(
        &mut self,
        factory: &dyn Factory<RequestScope>,
        startup: Option<Duration>,
    ) -> Result<()> {
        let scope = match startup {
            Some(budget) => startup_scope(budget, &self.ctx.clock)?,
            None => RequestScope::untimed(RequestId([0; 16]), self.ctx.clock.clone())?,
        };
        self.prepare(true)?;
        self.runtime.run(factory, &scope)
    }
    pub fn run_with_scope(
        &mut self,
        factory: &dyn Factory<RequestScope>,
        scope: &RequestScope,
    ) -> Result<()> {
        self.prepare(true)?;
        self.runtime.run_with_scope(factory, scope)
    }
    #[cfg(test)]
    fn start_recipe(
        &mut self,
        factory: Arc<dyn FaultRecipe + Send>,
        scope: &RequestScope,
    ) -> Result<()> {
        self.start_with_allocator(factory, scope, security::try_pair)
    }

    #[cfg(test)]
    fn start_with_allocator(
        &mut self,
        factory: Arc<dyn FaultRecipe + Send>,
        scope: &RequestScope,
        allocate: impl FnMut(WorkerId, u64, NonZeroUsize) -> Result<(IoCryptoPort, CryptoPort)>,
    ) -> Result<()> {
        self.prepare(false)?;
        let resources = self.allocate(&*factory, allocate)?;
        self.runtime
            .start(Arc::new(Adapter { factory, resources }), scope)
    }
    /// Stop I/O admission first. Drive both roles during I/O drain, then close
    /// crypto submissions and reap all completions. Deadline expiry requests
    /// cancellation but does not release resources before completion fences.
    pub fn drain(&mut self, scope: &RequestScope) -> Result<()> {
        self.runtime.drain(scope)
    }
    /// After drain, shut down both services and fence kernel/NIC references.
    /// Never terminate crypto with an outstanding job or unconsumed completion.
    pub fn shutdown(&mut self, scope: &RequestScope) -> Result<()> {
        self.runtime.shutdown(scope)
    }
    /// Join every I/O and unique crypto OS thread, including partial startup.
    /// Cannot succeed while a service can still access its retained resources.
    pub fn join(&mut self) -> Result<()> {
        self.runtime.join()
    }
    /// Ordered start, budgeted drive, drain, shutdown, and join (also on failure).
    #[cfg(test)]
    fn run_recipe(&mut self, factory: &dyn FaultRecipe) -> Result<()> {
        let scope = lifecycle_scope(&self.ctx.clock)?;
        self.run_inner(factory, &scope, false)
    }

    /// Unlike `run`, also treats this scope's cancellation/deadline as a request
    /// to stop the steady-state loop. Neither form truncates completion fencing.
    #[cfg(test)]
    fn run_recipe_with_scope(
        &mut self,
        factory: &dyn FaultRecipe,
        scope: &RequestScope,
    ) -> Result<()> {
        self.run_inner(factory, scope, true)
    }

    fn prepare(&mut self, caller_is_worker: bool) -> Result<()> {
        if self.runtime.stats().coordinators != 0 || self.plan.pairs.is_empty() {
            return Err(Error::InvalidConfiguration);
        }
        let mut workers = HashSet::new();
        let mut crypto_locations = HashMap::new();
        for pair in &self.plan.pairs {
            if !workers.insert(pair.worker) {
                return Err(Error::InvalidConfiguration);
            }
            if matches!((pair.io.numa_node, pair.crypto.numa_node), (Some(io), Some(crypto)) if io != crypto)
            {
                return Err(Error::InvalidConfiguration);
            }
            // Public plan literals bypass discovery. One execution CPU must have
            // one consistent topology record across all of its shared shards.
            let location = (pair.crypto.package, pair.crypto.core, pair.crypto.numa_node);
            if crypto_locations
                .insert(pair.crypto.cpu, location)
                .is_some_and(|previous| previous != location)
            {
                return Err(Error::InvalidConfiguration);
            }
        }
        self.runtime = Group::new(runtime_plan(&self.plan));
        if self.observe_signal {
            self.runtime.observe_stop_signal();
        }
        self.runtime.validate(caller_is_worker)?;
        self.generation = self
            .generation
            .checked_add(1)
            .ok_or(Error::InvalidConfiguration)?;
        Ok(())
    }

    #[cfg(test)]
    fn allocate(
        &self,
        factory: &dyn FaultRecipe,
        mut allocate: impl FnMut(WorkerId, u64, NonZeroUsize) -> Result<(IoCryptoPort, CryptoPort)>,
    ) -> Result<Resources> {
        // Allocate every endpoint before spawning even the coordinator.
        let resources = Resources::with_allocator(
            factory.limits(),
            self.plan.pairs.iter().map(|pair| pair.worker).collect(),
            self.generation,
            self.ctx.clone(),
            &mut allocate,
        )?;
        resources.share_crypto(self.plan.crypto_share_keys())?;
        resources.bind_helpers(self.plan.crypto_helpers())?;
        Ok(resources)
    }

    #[cfg(test)]
    fn run_inner(
        &mut self,
        factory: &dyn FaultRecipe,
        scope: &RequestScope,
        check_scope: bool,
    ) -> Result<()> {
        self.run_with_allocator(factory, scope, check_scope, security::try_pair)
    }

    #[cfg(test)]
    fn run_with_allocator(
        &mut self,
        factory: &dyn FaultRecipe,
        scope: &RequestScope,
        check_scope: bool,
        allocate: impl FnMut(WorkerId, u64, NonZeroUsize) -> Result<(IoCryptoPort, CryptoPort)>,
    ) -> Result<()> {
        self.prepare(true)?;
        let resources = self.allocate(factory, allocate)?;
        let adapter = Adapter { factory, resources };
        if check_scope {
            self.runtime.run_with_scope(&adapter, scope)
        } else {
            self.runtime.run(&adapter, scope)
        }
    }
}

impl Drop for WorkerGroup {
    fn drop(&mut self) {
        let _ = self.join();
    }
}

fn driver_waker(runtime: Option<&WorkerRuntime>) -> Result<Waker> {
    let reactor = runtime.map(|runtime| runtime.reactor.waker()).transpose()?;
    Ok(crate::drivers::thread_waker(reactor))
}

/// Independently drive resource completions while a service future borrows its
/// graph. The generic group owns scheduling, cancellation, and lifecycle phases.
fn drive_local<'a>(
    operation: Operation<'a, ()>,
    runtime: &'a WorkerRuntime,
    reporter: Option<&'a FailureReporter<Error>>,
) -> Operation<'a, ()> {
    drive_local_with(operation, reporter, move |waker| {
        runtime.crypto.register_driver(waker);
        poll_runtime(runtime)
    })
}

/// Parks a lifecycle driver in the worker's reactor: completions, its wake
/// handle (cross-thread and phase-change wakes), and its timers.
struct ReactorPark(Rc<Reactor>);

impl crate::lifecycle::Park<Error> for ReactorPark {
    fn wait_timeout(&self, maximum: Duration) -> Duration {
        self.0.next_deadline().map_or(maximum, |at| {
            maximum.min(at.saturating_duration_since(self.0.ctx().clock.now()))
        })
    }

    fn park(&mut self, timeout: Duration) -> Result<()> {
        // Even a zero wait submits SQEs queued during the lifecycle poll.
        self.0
            .wait(timeout)
            .inspect_err(|error| log_fatal("io-reactor-wait", *error))
    }
}

/// Attribute a runtime error that is about to end the worker group. The process
/// exit message carries only the error, so name the failing stage first.
fn log_fatal(stage: &str, error: Error) {
    if error != Error::Canceled {
        eprintln!("racer: stage={stage} fatal error={error:?}");
    }
}

/// Fixed budget for lifecycle phases: standalone startup and every teardown.
pub(crate) const LIFECYCLE_TIMEOUT: Duration = Duration::from_secs(30);

fn lifecycle_scope(clock: &racer_io::Clock) -> Result<RequestScope> {
    startup_scope(LIFECYCLE_TIMEOUT, clock)
}

fn startup_scope(budget: Duration, clock: &racer_io::Clock) -> Result<RequestScope> {
    RequestScope::with_clock(RequestId([0; 16]), clock.now() + budget, clock.clone())
}

fn poll_runtime(runtime: &WorkerRuntime) -> Result<()> {
    // Reap before draining crypto. Reap acknowledges previous notifications
    // before consuming completions. Draining crypto afterwards receives work
    // published before that acknowledgment; later publications leave a new
    // notification that prevents parking or interrupts an already parked lane.
    let reactor = runtime.reactor.poll_budgeted(WORK_BUDGET);
    let crypto = runtime.crypto.poll_budgeted(WORK_BUDGET);
    reactor.map(|_| ()).and(crypto)
}

fn fence_runtime<'a>(runtime: &'a WorkerRuntime, scope: &'a RequestScope) -> Operation<'a, ()> {
    // Service drain has ended: detach any delivery waiters it left behind, while
    // still retaining every accepted job until the engine returns its completion.
    Box::pin(async move {
        let fence_scope = lifecycle_scope(scope.clock()).unwrap_or_else(|_| scope.clone());
        let canceled = fence_scope.cancel();
        let (crypto, reactor) =
            futures::join!(runtime.crypto.drain(&fence_scope), runtime.reactor.drain());
        // Backend failures do not relax ownership fences. A permanently failed
        // backend can therefore prevent join; leaking live owners is not success.
        // The enclosing driver keeps polling resources even if a drain failed.
        std::future::poll_fn(|_| {
            if runtime.crypto.outstanding() == 0 && runtime.reactor.in_flight() == 0 {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
        canceled.and(crypto).and(reactor)
    })
}

fn runtime_plan(plan: &AffinityPlan) -> Plan {
    Plan {
        lanes: plan
            .pairs
            .iter()
            .map(|pair| Lane {
                name: format!("racer-io-{}", pair.worker.0),
                cpu: pair.io.cpu,
            })
            .collect(),
        helpers: plan
            .crypto_groups()
            .into_iter()
            .zip(plan.crypto_helper_lanes())
            .map(|(group, lanes)| {
                let cpu = plan.pairs[group[0]].crypto.cpu;
                Helper {
                    name: format!("racer-crypto-{cpu}"),
                    cpu,
                    lanes,
                }
            })
            .collect(),
        max_threads: plan.max_threads,
    }
}
/// One helper's shared runtime binding, assigned before any thread starts.
struct HelperBinding {
    share: Arc<security::CryptoShare>,

    /// Unique within `share`; keys the share's idle list.
    id: usize,

    /// Representative lane worker, used by test factories for placement checks.
    worker: WorkerId,
}

/// Per-lane and per-helper ownership installed by `share_crypto`.
struct Sharing {
    shares: Vec<Arc<security::CryptoShare>>,

    /// Lane -> (share index, slot in that share).
    lanes: Vec<(usize, usize)>,

    helpers: Vec<HelperBinding>,
}

/// One-shot paired endpoints retained until their owning services are constructed.
pub struct Resources {
    limits: Limits,

    workers: Vec<WorkerId>,

    ports: Vec<Mutex<(Option<IoCryptoPort>, Option<CryptoPort>)>>,

    /// Installed once before helpers start; shares own lane worker endpoints.
    sharing: Mutex<Option<Sharing>>,

    ctx: racer_io::WorkerCtx,

    iowq: Vec<racer_io::ring::IowqConfig>,
}

impl Resources {
    /// Allocate all paired endpoints before any service thread starts.
    pub fn new(
        limits: Limits,
        workers: Vec<WorkerId>,
        generation: u64,
        ctx: racer_io::WorkerCtx,
    ) -> Result<Self> {
        Self::with_allocator(limits, workers, generation, ctx, security::try_pair)
    }

    /// Share transactional endpoint construction with fault-injected startup tests.
    fn with_allocator(
        limits: Limits,
        workers: Vec<WorkerId>,
        generation: u64,
        ctx: racer_io::WorkerCtx,
        mut allocate: impl FnMut(
            WorkerId,
            u64,
            std::num::NonZeroUsize,
        ) -> Result<(IoCryptoPort, CryptoPort)>,
    ) -> Result<Self> {
        let mut unique = HashSet::new();
        if workers.is_empty() || workers.iter().any(|worker| !unique.insert(*worker)) {
            return Err(Error::InvalidConfiguration);
        }
        let mut ports = Vec::new();
        ports
            .try_reserve_exact(workers.len())
            .map_err(|_| Error::Overloaded)?;
        for worker in &workers {
            let (io, crypto) = allocate(*worker, generation, limits.queue_entries)?;
            ports.push(Mutex::new((Some(io), Some(crypto))));
        }
        Ok(Self {
            limits,
            workers,
            ports,
            sharing: Mutex::new(None),
            ctx,
            iowq: Vec::new(),
        })
    }

    /// Attach the final, resource-funded placement before any lane starts.
    pub(crate) fn with_iowq(mut self, plan: &AffinityPlan) -> Result<Self> {
        if self
            .workers
            .iter()
            .copied()
            .ne(plan.pairs.iter().map(|pair| pair.worker))
        {
            return Err(Error::InvalidConfiguration);
        }
        self.iowq = plan.iowq_configs()?;
        Ok(self)
    }

    /// Let crypto helpers run queued jobs of other lanes with the same key,
    /// the NUMA node of the lane's crypto helper. `keys` holds one key per
    /// lane. Shares of different known nodes are linked, so a job for memory
    /// on another node can run on that node's helpers.
    ///
    /// Each lane's worker endpoint moves into its share here, before any
    /// helper starts. The share keeps it until all lanes and helpers fence.
    pub fn share_crypto(&self, keys: impl IntoIterator<Item = Option<usize>>) -> Result<()> {
        let keys = keys.into_iter().collect::<Vec<_>>();
        if keys.len() != self.ports.len() {
            return Err(Error::InvalidConfiguration);
        }
        let mut sharing = self.sharing.lock().map_err(|_| Error::Io)?;
        if sharing.is_some() {
            return Err(Error::InvalidConfiguration);
        }
        let mut groups = BTreeMap::<Option<usize>, Vec<usize>>::new();
        for (lane, key) in keys.iter().enumerate() {
            groups.entry(*key).or_default().push(lane);
        }
        let mut shares = Vec::new();
        let mut lanes = vec![(0, 0); keys.len()];
        for (node, grouped) in groups {
            let share = security::CryptoShare::on_node(grouped.len(), node);
            let share_index = shares.len();
            for (slot, lane) in grouped.into_iter().enumerate() {
                let port = self.ports[lane]
                    .lock()
                    .map_err(|_| Error::Io)?
                    .1
                    .take()
                    .ok_or(Error::Io)?;
                share.install(slot, port);
                lanes[lane] = (share_index, slot);
            }
            shares.push(share);
        }
        security::CryptoShare::link(&shares);
        *sharing = Some(Sharing {
            shares,
            lanes,
            helpers: Vec::new(),
        });
        Ok(())
    }

    /// Bind each helper index to its share and helper id, in plan order.
    /// Helpers may serve lanes shared with other helpers; every lane a helper
    /// lists must belong to the same share. An empty lane set gets an empty
    /// share so a zero-lane helper can still start and fence.
    pub fn bind_helpers(
        &self,
        helpers: impl IntoIterator<Item = (usize, Vec<usize>)>,
    ) -> Result<()> {
        let mut sharing = self.sharing.lock().map_err(|_| Error::Io)?;
        let sharing = sharing.as_mut().ok_or(Error::InvalidConfiguration)?;
        let mut next_id = vec![0usize; sharing.shares.len()];
        let mut bindings = Vec::new();
        for (worker, lanes) in helpers {
            let worker = *self
                .workers
                .get(worker)
                .ok_or(Error::InvalidConfiguration)?;
            let Some(&first) = lanes.first() else {
                let share = security::CryptoShare::new(0);
                bindings.push(HelperBinding {
                    share,
                    id: 0,
                    worker,
                });
                continue;
            };
            let share_index = sharing
                .lanes
                .get(first)
                .ok_or(Error::InvalidConfiguration)?
                .0;
            for &other in &lanes[1..] {
                if sharing.lanes.get(other).map(|binding| binding.0) != Some(share_index) {
                    return Err(Error::InvalidConfiguration);
                }
            }
            let share = sharing.shares[share_index].clone();
            let id = next_id[share_index];
            next_id[share_index] += 1;
            bindings.push(HelperBinding { share, id, worker });
        }
        sharing.helpers = bindings;
        Ok(())
    }

    #[cfg(test)]
    fn lane_share(&self, lane: usize) -> Option<(Arc<security::CryptoShare>, usize)> {
        let sharing = self.sharing.lock().ok()?;
        let sharing = sharing.as_ref()?;
        let (share, slot) = *sharing.lanes.get(lane)?;
        Some((sharing.shares[share].clone(), slot))
    }

    pub fn abandon_lane(&self, lane: usize) -> Result<()> {
        if let Some(port) = self
            .ports
            .get(lane)
            .ok_or(Error::InvalidConfiguration)?
            .lock()
            .map_err(|_| Error::Io)?
            .0
            .take()
        {
            port.close_submissions()?;
        }
        Ok(())
    }
    /// Construct on the owning I/O thread. Retain resources even when graph
    /// construction fails so group teardown closes and fences them.
    pub fn build_lane(
        &self,
        lane: usize,
        build: impl FnOnce(WorkerId, WorkerRuntime) -> Result<Box<dyn Service<RequestScope>>>,
    ) -> Result<Box<dyn Service<RequestScope>>> {
        let port = self
            .ports
            .get(lane)
            .ok_or(Error::InvalidConfiguration)?
            .lock()
            .map_err(|_| Error::Io)?
            .0
            .take()
            .ok_or(Error::Io)?;
        let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
            self.limits.clone(),
        )));
        let reactor = Reactor::new(
            admission.clone(),
            &racer_io::Env::new(racer_io::Driver::Uring, self.ctx.clone()),
        );
        let reactor = match self.iowq.get(lane) {
            Some(config) => reactor.with_iowq(config.clone()),
            None => reactor,
        };
        let runtime = WorkerRuntime {
            reactor: Rc::new(reactor),
            admission,
            crypto: Rc::new(CryptoClient::new(port)),
        };
        let built = build(
            self.workers[lane],
            WorkerRuntime {
                reactor: runtime.reactor.clone(),
                admission: runtime.admission.clone(),
                crypto: runtime.crypto.clone(),
            },
        );
        Ok(Box::new(IoService {
            runtime,
            built,
            reporter: None,
        }))
    }
    /// Construct one helper service for `helper`. With a sharing plan the
    /// service is an identical helper of its share and owns no lane endpoint.
    /// Without one, fall back to the legacy one-lane endpoint at this index.
    pub fn build_helper(
        &self,
        helper: usize,
        build: impl FnOnce(WorkerId, CryptoRuntime) -> Result<Box<dyn Service<RequestScope>>>,
    ) -> Result<Box<dyn Service<RequestScope>>> {
        let shared = {
            let sharing = self.sharing.lock().map_err(|_| Error::Io)?;
            sharing.as_ref().map(|sharing| {
                sharing
                    .helpers
                    .get(helper)
                    .map(|binding| (binding.share.clone(), binding.id, binding.worker))
                    .ok_or(Error::InvalidConfiguration)
            })
        };
        if let Some(shared) = shared {
            let (share, id, worker) = shared?;
            return build(worker, CryptoRuntime::shared(share, id, self.ctx.clone()));
        }
        let port = self
            .ports
            .get(helper)
            .ok_or(Error::InvalidConfiguration)?
            .lock()
            .map_err(|_| Error::Io)?
            .1
            .take()
            .ok_or(Error::Io)?;
        build(
            self.workers[helper],
            CryptoRuntime::new(port, self.ctx.clone()),
        )
    }
}
#[cfg(test)]
struct Adapter<F> {
    factory: F,
    resources: Resources,
}
#[cfg(test)]
impl<F> Factory<RequestScope> for Adapter<F>
where
    F: Deref + Sync,
    F::Target: FaultRecipe,
{
    fn abandon_lane(&self, lane: usize) -> Result<()> {
        self.resources.abandon_lane(lane)
    }
    fn build_lane(&self, lane: usize) -> Result<Box<dyn Service<RequestScope>>> {
        self.resources
            .build_lane(lane, |worker, runtime| self.factory.build(worker, runtime))
    }
    fn build_helper(&self, helper: usize) -> Result<Box<dyn Service<RequestScope>>> {
        self.resources.build_helper(helper, |worker, runtime| {
            self.factory.build_crypto(worker, runtime)
        })
    }
    fn teardown_scope(&self, startup: &RequestScope) -> RequestScope {
        lifecycle_scope(startup.clock()).unwrap_or_else(|_| startup.clone())
    }
}
struct IoService {
    runtime: WorkerRuntime,
    built: Result<Box<dyn Service<RequestScope>>>,
    reporter: Option<FailureReporter<Error>>,
}
impl Service<RequestScope> for IoService {
    fn set_failure_reporter(&mut self, reporter: FailureReporter<Error>) {
        if let Ok(service) = &mut self.built {
            service.set_failure_reporter(reporter.clone());
        }
        self.reporter = Some(reporter);
    }
    fn waker(&self) -> Result<Waker> {
        driver_waker(Some(&self.runtime))
    }
    fn register_driver(&self, waker: &Waker) {
        self.runtime.crypto.register_driver(waker);
        if let Ok(service) = &self.built {
            service.register_driver(waker);
        }
    }
    fn start<'a>(&'a mut self, scope: &'a RequestScope) -> Operation<'a, ()> {
        match &mut self.built {
            Ok(service) => drive_local(service.start(scope), &self.runtime, self.reporter.as_ref()),
            Err(error) => {
                let error = *error;
                Box::pin(async move { Err(error) })
            }
        }
    }
    fn poll_budgeted(&mut self, cx: &mut Context<'_>, budget: usize) -> Result<()> {
        self.runtime.crypto.register_driver(cx.waker());
        poll_runtime(&self.runtime).inspect_err(|error| log_fatal("io-runtime-poll", *error))?;
        if let Ok(service) = &mut self.built {
            let _turn = self.runtime.crypto.begin_turn();
            service.poll_budgeted(cx, budget)?;
        }
        Ok(())
    }
    fn wait_timeout(&self, maximum: Duration) -> Duration {
        let maximum = self.runtime.reactor.next_deadline().map_or(maximum, |at| {
            maximum.min(at.saturating_duration_since(self.runtime.reactor.ctx().clock.now()))
        });
        self.built.as_ref().map_or(maximum, |service| {
            service.wait_timeout(maximum).min(maximum)
        })
    }
    fn parker(&self) -> Box<dyn crate::lifecycle::Park<Error>> {
        Box::new(ReactorPark(self.runtime.reactor.clone()))
    }
    fn stop_admission(&mut self) -> Result<()> {
        self.runtime.admission.stop();
        match &mut self.built {
            Ok(service) => service.stop_admission(),
            Err(_) => Ok(()),
        }
    }
    fn drain<'a>(&'a mut self, scope: &'a RequestScope) -> Operation<'a, ()> {
        match &mut self.built {
            Ok(service) => drive_local(service.drain(scope), &self.runtime, self.reporter.as_ref()),
            Err(_) => Box::pin(async { Ok(()) }),
        }
    }
    fn close(&mut self) -> Result<()> {
        let inner = match &mut self.built {
            Ok(service) => service.close(),
            Err(_) => Ok(()),
        };
        let runtime = self.runtime.crypto.close_submissions();
        inner.and(runtime)
    }
    fn fence<'a>(&'a mut self, scope: &'a RequestScope) -> Operation<'a, ()> {
        let runtime = fence_runtime(&self.runtime, scope);
        let inner = match &mut self.built {
            Ok(service) => service.fence(scope),
            Err(_) => Box::pin(async { Ok(()) }),
        };
        // One resource turn precedes both fences. Sibling or phase-local drivers
        // would acknowledge wakes produced by an already-polled pending fence.
        drive_local(
            Box::pin(async move {
                // Neither an error nor a pending independent resource may skip
                // the other owner's fence. Keep driving both to completion.
                let (inner, runtime) = futures::join!(inner, runtime);
                inner.and(runtime)
            }),
            &self.runtime,
            self.reporter.as_ref(),
        )
    }
    fn shutdown<'a>(&'a mut self, scope: &'a RequestScope) -> Operation<'a, ()> {
        match &mut self.built {
            Ok(service) => drive_local(
                service.shutdown(scope),
                &self.runtime,
                self.reporter.as_ref(),
            ),
            Err(_) => Box::pin(async { Ok(()) }),
        }
    }
}

#[cfg(test)]
fn colocated_plan(max_threads: usize, workers: u16) -> AffinityPlan {
    let location = crate::affinity::CpuLocation {
        cpu: *current_cpus().unwrap().first().unwrap(),
        package: 0,
        core: 0,
        numa_node: None,
    };
    AffinityPlan {
        pairs: (0..workers)
            .map(|id| WorkerPair {
                worker: WorkerId(id),
                io: location.clone(),
                crypto: location.clone(),
                nic: None,
            })
            .collect(),
        max_threads,
        owner_cpu: None,
    }
}

#[cfg(test)]
mod fence_tests;

#[cfg(test)]
mod tests {
    mod batching;

    use super::*;
    use racer_wire::control::CacheId;
    use std::thread;

    #[test]
    fn iowq_policy_uses_final_numa_local_io_cpus_and_one_cpu_per_lane() {
        let mut plan = colocated_plan(12, 5);
        for (pair, (cpu, node)) in plan.pairs.iter_mut().zip([
            (3, Some(0)),
            (65, Some(1)),
            (1024, Some(0)),
            (9, None),
            (11, None),
        ]) {
            pair.io.cpu = cpu;
            pair.io.numa_node = node;
            pair.crypto.cpu = 127;
        }
        let policies = plan.iowq_configs().unwrap();
        let expected = [vec![3, 1024], vec![65], vec![3, 1024], vec![9], vec![11]];
        for (policy, expected) in policies.iter().zip(expected) {
            assert_eq!(policy.cpu_budget(), 1);
            assert_eq!(policy.cpus(), &expected.into_iter().collect());
            assert!(!policy.cpus().contains(&127), "do not use crypto CPUs");
        }
        plan.reduce_workers(2);
        let policies = plan.iowq_configs().unwrap();
        assert_eq!(policies[0].cpus(), &std::collections::BTreeSet::from([3]));
        assert_eq!(policies[1].cpus(), &std::collections::BTreeSet::from([65]));
    }

    #[test]
    fn iowq_resources_require_exact_worker_order_and_preserve_unplanned_users() {
        let env = racer_io::Env::host();
        let limits = crate::test_support::cluster::config(false).limits;
        let plan = colocated_plan(4, 2);
        let resources = Resources::new(
            limits.clone(),
            vec![WorkerId(0), WorkerId(1)],
            1,
            env.ctx.clone(),
        )
        .unwrap();
        assert!(
            resources.iowq.is_empty(),
            "generic resources preserve kernel policy"
        );
        let resources = resources.with_iowq(&plan).unwrap();
        assert_eq!(resources.iowq, plan.iowq_configs().unwrap());
        for workers in [vec![WorkerId(0)], vec![WorkerId(1), WorkerId(0)]] {
            let resources = Resources::new(limits.clone(), workers, 1, env.ctx.clone()).unwrap();
            assert!(matches!(
                resources.with_iowq(&plan),
                Err(Error::InvalidConfiguration)
            ));
        }
    }

    #[test]
    fn iowq_resources_pass_policy_to_the_owning_lane_reactor() {
        thread::spawn(|| {
            let env = racer_io::Env::host();
            if crate::test_support::enrollment::reactor(&env).is_none() {
                return;
            }
            let plan = colocated_plan(4, 1);
            crate::affinity::pin_cpu(plan.pairs[0].io.cpu).unwrap();
            let limits = crate::test_support::cluster::config(false).limits;
            let entries = limits.queue_entries.get() as u32;
            let resources = Resources::new(limits, vec![WorkerId(0)], 1, env.ctx)
                .unwrap()
                .with_iowq(&plan)
                .unwrap();
            let mut built = false;
            let service = resources
                .build_lane(0, |worker, runtime| {
                    built = true;
                    assert_eq!(worker, WorkerId(0));
                    assert_eq!(runtime.reactor.iowq_state(), None);
                    runtime.reactor.init().unwrap();
                    let state = runtime
                        .reactor
                        .iowq_state()
                        .expect("production lane policy");
                    assert_eq!(state.max_workers, [entries.min(4), entries]);
                    Err(Error::Unavailable)
                })
                .unwrap();
            assert!(built);
            drop(service);
        })
        .join()
        .unwrap();
    }

    /// Lanes with the same key share one crypto group with dense lane slots.
    #[test]
    fn crypto_sharing_groups_lanes_by_key() {
        let env = racer_io::Env::host();
        let limits = crate::test_support::cluster::config(false).limits;
        let resources =
            Resources::new(limits, (0..4).map(WorkerId).collect(), 1, env.ctx.clone()).unwrap();
        assert_eq!(
            resources.share_crypto([Some(0)]),
            Err(Error::InvalidConfiguration)
        );
        resources
            .share_crypto([Some(0), Some(1), Some(0), None])
            .unwrap();
        let shared = (0..4)
            .map(|lane| resources.lane_share(lane).unwrap())
            .collect::<Vec<_>>();
        assert!(Arc::ptr_eq(&shared[0].0, &shared[2].0));
        assert!(!Arc::ptr_eq(&shared[0].0, &shared[1].0));
        assert!(!Arc::ptr_eq(&shared[0].0, &shared[3].0));
        assert_eq!(
            (shared[0].1, shared[2].1, shared[1].1, shared[3].1),
            (0, 1, 0, 0)
        );
    }

    #[test]
    fn exact_twenty_endpoint_pairs_close_independently() {
        let env = racer_io::Env::host();
        let limits = crate::test_support::cluster::config(false).limits;
        let resources =
            Resources::new(limits, (0..20).map(WorkerId).collect(), 42, env.ctx.clone()).unwrap();
        let mut peers = resources
            .ports
            .iter()
            .map(|ports| ports.lock().unwrap().1.take().unwrap())
            .collect::<Vec<_>>();
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        for closed in 0..20 {
            resources.abandon_lane(closed).unwrap();
            for (index, peer) in peers.iter_mut().enumerate() {
                let result = peer.poll_job(&mut cx);
                if index <= closed {
                    assert!(matches!(result, Poll::Ready(Ok(None))));
                } else {
                    assert!(
                        result.is_pending(),
                        "closing lane {closed} affected lane {index}"
                    );
                }
            }
        }
    }

    /// Validate before allocation and stop at the first failed endpoint pair.
    #[test]
    fn endpoint_allocator_preserves_order_generation_and_failure_boundary() {
        let env = racer_io::Env::host();
        let limits = crate::test_support::cluster::config(false).limits;
        for workers in [vec![], vec![WorkerId(7), WorkerId(7)]] {
            assert!(matches!(
                Resources::with_allocator(
                    limits.clone(),
                    workers,
                    9,
                    env.ctx.clone(),
                    |_, _, _| { panic!("invalid worker set reached allocator") }
                ),
                Err(Error::InvalidConfiguration)
            ));
        }
        for fail in [false, true] {
            let mut calls = Vec::new();
            let result = Resources::with_allocator(
                limits.clone(),
                vec![WorkerId(7), WorkerId(3), WorkerId(9)],
                42,
                env.ctx.clone(),
                |worker, generation, capacity| {
                    calls.push(worker);
                    assert_eq!(generation, 42);
                    assert_eq!(capacity, limits.queue_entries);
                    if fail && worker == WorkerId(3) {
                        return Err(Error::Overloaded);
                    }
                    security::try_pair(worker, generation, capacity)
                },
            );
            if fail {
                assert!(matches!(result, Err(Error::Overloaded)));
                assert_eq!(calls, vec![WorkerId(7), WorkerId(3)]);
            } else {
                let resources = result.unwrap();
                assert_eq!(calls, resources.workers);
                assert_eq!(calls, vec![WorkerId(7), WorkerId(3), WorkerId(9)]);
                assert_eq!(resources.ports.len(), 3);
            }
        }
    }

    /// A later failure drops previously allocated I/O endpoints, closing their peers.
    #[test]
    fn endpoint_allocator_failure_releases_earlier_ports() {
        let env = racer_io::Env::host();
        let limits = crate::test_support::cluster::config(false).limits;
        let mut retained_peer = None;
        let result = Resources::with_allocator(
            limits,
            vec![WorkerId(0), WorkerId(1)],
            42,
            env.ctx.clone(),
            |worker, generation, capacity| {
                if worker == WorkerId(1) {
                    return Err(Error::Overloaded);
                }
                let (io, peer) = security::try_pair(worker, generation, capacity)?;
                retained_peer = Some(peer);
                // Keep the real peer as a drop observer; no service uses the substitute.
                let (_, substitute) = security::try_pair(worker, generation, capacity)?;
                Ok((io, substitute))
            },
        );
        assert!(matches!(result, Err(Error::Overloaded)));
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert!(matches!(
            retained_peer.unwrap().poll_job(&mut cx),
            Poll::Ready(Ok(None))
        ));
    }

    #[test]
    fn io_wait_forwards_and_observes_post_poll_policy() {
        use std::cell::Cell;
        let env = racer_io::Env::host();
        struct Waiting {
            polled: Rc<Cell<bool>>,
            observed: Rc<Cell<usize>>,
        }
        impl Service<RequestScope> for Waiting {
            fn start<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
                Box::pin(async { Ok(()) })
            }
            fn poll_budgeted(&mut self, _: &mut Context<'_>, _: usize) -> Result<()> {
                self.polled.set(true);
                Ok(())
            }
            fn wait_timeout(&self, maximum: Duration) -> Duration {
                self.observed.set(self.observed.get() + 1);
                if self.polled.get() {
                    Duration::ZERO
                } else {
                    maximum * 2
                }
            }
            fn drain<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
                Box::pin(async { Ok(()) })
            }
            fn shutdown<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
                Box::pin(async { Ok(()) })
            }
        }
        let limits = crate::test_support::cluster::config(false).limits;
        let (port, _engine) = security::pair(WorkerId(0), 0, limits.queue_entries);
        let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(limits)));
        let polled = Rc::new(Cell::new(false));
        let observed = Rc::new(Cell::new(0));
        let mut service = IoService {
            runtime: WorkerRuntime {
                reactor: Rc::new(Reactor::new(admission.clone(), &env)),
                admission,
                crypto: Rc::new(CryptoClient::new(port)),
            },
            built: Ok(Box::new(Waiting {
                polled: polled.clone(),
                observed: observed.clone(),
            })),
            reporter: None,
        };
        assert_eq!(service.wait_timeout(IDLE_WAIT), IDLE_WAIT);
        assert_eq!(observed.get(), 1);
        service
            .poll_budgeted(&mut Context::from_waker(Waker::noop()), 1)
            .unwrap();
        assert!(polled.get());
        assert_eq!(observed.get(), 1, "polling does not wait");
        assert_eq!(service.wait_timeout(IDLE_WAIT), Duration::ZERO);
        assert_eq!(observed.get(), 2);
        service.built = Err(Error::Unavailable);
        assert_eq!(service.wait_timeout(IDLE_WAIT), IDLE_WAIT);
    }

    #[test]
    fn direct_factory_resources_validate_sets_consume_once_and_fence() {
        use crate::lifecycle::Factory;
        let env = racer_io::Env::host();
        let limits = crate::test_support::cluster::config(false).limits;
        for workers in [vec![], vec![WorkerId(7), WorkerId(7)]] {
            assert!(matches!(
                Resources::new(limits.clone(), workers, 9, env.ctx.clone()),
                Err(Error::InvalidConfiguration)
            ));
        }
        let resources =
            Resources::new(limits.clone(), vec![WorkerId(7)], 9, env.ctx.clone()).unwrap();
        assert_eq!(resources.abandon_lane(1), Err(Error::InvalidConfiguration));
        resources.abandon_lane(0).unwrap();
        resources.abandon_lane(0).unwrap();
        assert!(matches!(
            resources.build_lane(0, |_, _| unreachable!("abandoned lane")),
            Err(Error::Io)
        ));
        assert!(matches!(
            resources.build_helper(1, |_, _| unreachable!("invalid lane")),
            Err(Error::InvalidConfiguration)
        ));
        let helper = resources
            .build_helper(0, |worker, runtime| {
                assert_eq!(worker, WorkerId(7));
                Ok(Box::new(crate::security::PageCryptoEngine::new(runtime)))
            })
            .unwrap();
        assert!(matches!(
            resources.build_helper(0, |_, _| unreachable!("consumed helper")),
            Err(Error::Io)
        ));
        drop(helper);

        struct DirectFactory(Resources);
        impl Factory<RequestScope> for DirectFactory {
            fn build_lane(&self, lane: usize) -> Result<Box<dyn Service<RequestScope>>> {
                self.0.build_lane(lane, |_, _| Ok(Box::new(Local)))
            }
            fn build_helper(&self, lane: usize) -> Result<Box<dyn Service<RequestScope>>> {
                self.0.build_helper(lane, |_, runtime| {
                    Ok(Box::new(crate::security::PageCryptoEngine::new(runtime)))
                })
            }
            fn abandon_lane(&self, lane: usize) -> Result<()> {
                self.0.abandon_lane(lane)
            }
            fn teardown_scope(&self, _: &RequestScope) -> RequestScope {
                lifecycle_scope(&racer_io::Clock::host()).unwrap()
            }
        }
        struct Local;
        impl Service<RequestScope> for Local {
            fn start<'a>(&'a mut self, scope: &'a RequestScope) -> Operation<'a, ()> {
                Box::pin(async move { scope.check() })
            }
            fn poll_budgeted(&mut self, _: &mut Context<'_>, _: usize) -> Result<()> {
                Ok(())
            }
            fn drain<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
                Box::pin(async { Ok(()) })
            }
            fn shutdown<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
                Box::pin(async { Ok(()) })
            }
        }
        let mut group = WorkerGroup::new(colocated_plan(3, 1), env.ctx.clone());
        let factory = Arc::new(DirectFactory(
            Resources::new(limits, vec![WorkerId(0)], 10, env.ctx.clone()).unwrap(),
        ));
        let scope = lifecycle_scope(&env.ctx.clock).unwrap();
        group.start(factory, &scope).unwrap();
        group.drain(&scope).unwrap();
        group.shutdown(&scope).unwrap();
        group.join().unwrap();
    }
    mod affinity {
        //! Racer NIC-local role assignment using runtime-discovered topology.
        //!
        //! I/O shards share NUMA-local crypto threads at approximately a 2:1 ratio.
        //! Use every eligible physical core unless CPU or resource budgets limit workers.
        //! On a one-CPU cpuset, pin both roles to that CPU to preserve progress.
        //! Quotas limit execution time, not CPU affinity. Keep rail selection deterministic
        //! across nodes; local pair placement must not change the page's selected rail.
        //! Opt-in SMT counts allowed logical CPUs. Reactors prefer distinct physical cores.

        #[cfg(test)]
        use crate::affinity::CpuQuota;
        use crate::affinity::current_cpus;
        use crate::affinity::pin_cpu;
        use crate::affinity::set_cpus;
        use crate::worker::*;

        #[cfg(test)]
        mod tests {
            use super::*;
            use crate::config::DEFAULT_MAX_THREADS;
            use std::collections::BTreeSet;
            use std::num::NonZeroU64;

            fn topology(cores: usize, quota: Option<(u64, u64)>) -> EffectiveTopology {
                EffectiveTopology {
                    cpus: (0..cores)
                        .map(|cpu| CpuLocation {
                            cpu,
                            package: 0,
                            core: cpu,
                            numa_node: Some(0),
                        })
                        .collect(),
                    quota: quota.map(|(quota, period)| CpuQuota {
                        quota: NonZeroU64::new(quota).unwrap(),
                        period: NonZeroU64::new(period).unwrap(),
                    }),
                    nics: vec![],
                }
            }

            #[test]
            fn rdma_owner_gets_a_spare_cpu_off_busy_cores() {
                let mut config = crate::test_support::cluster::config(false);
                config.enable_rdma = true;
                config.max_threads = 31;
                let plan = AffinityPlan::from_topology(&config, topology(72, None), &[]).unwrap();
                let owner = plan.owner_cpu().unwrap();
                assert!(
                    plan.pairs
                        .iter()
                        .all(|pair| pair.io.cpu != owner && pair.crypto.cpu != owner),
                    "owner {owner} shares a worker CPU"
                );
                // Without RDMA no owner CPU is planned.
                config.enable_rdma = false;
                let plan = AffinityPlan::from_topology(&config, topology(72, None), &[]).unwrap();
                assert!(plan.owner_cpu.is_none());
            }

            #[test]
            fn spare_cpu_prefers_unused_core_then_local_node() {
                let at = |cpu, core, numa| CpuLocation {
                    cpu,
                    package: 0,
                    core,
                    numa_node: Some(numa),
                };
                let pair = WorkerPair {
                    worker: WorkerId(0),
                    io: at(0, 0, 0),
                    crypto: at(1, 1, 0),
                    nic: None,
                };
                // CPU 2 is an SMT sibling of the busy core 0; CPU 3 is a free
                // core on a remote node; CPU 4 is a free local core.
                let cpus = [
                    at(0, 0, 0),
                    at(1, 1, 0),
                    at(2, 0, 0),
                    at(3, 5, 1),
                    at(4, 6, 0),
                ];
                assert_eq!(
                    spare_cpu(&cpus, std::slice::from_ref(&pair)).unwrap().cpu,
                    4
                );
                assert_eq!(
                    spare_cpu(&cpus[..4], std::slice::from_ref(&pair))
                        .unwrap()
                        .cpu,
                    3
                );
                assert_eq!(
                    spare_cpu(&cpus[..3], std::slice::from_ref(&pair))
                        .unwrap()
                        .cpu,
                    2
                );
                assert!(spare_cpu(&cpus[..2], std::slice::from_ref(&pair)).is_none());
                // With no spare, the owner falls back to the first helper.
                let plan = AffinityPlan {
                    pairs: vec![pair],
                    max_threads: 2,
                    owner_cpu: None,
                };
                assert_eq!(plan.owner_cpu(), Some(1));
            }

            #[test]
            fn thirty_thread_baseline_preserves_twenty_io_and_ten_crypto_assignments() {
                let plan = AffinityPlan::place(30, topology(72, None), &[]).unwrap();
                assert_eq!(plan.max_threads, 30);
                assert_eq!(plan.pairs.len(), 20);
                for (index, pair) in plan.pairs.iter().enumerate() {
                    assert_eq!(pair.worker, WorkerId(index as u16));
                    assert_eq!(pair.io.cpu, index);
                    assert_eq!(pair.crypto.cpu, 20 + index % 10);
                    assert_eq!(pair.io.numa_node, Some(0));
                    assert_eq!(pair.crypto.numa_node, Some(0));
                }
                assert_eq!(
                    plan.crypto_groups(),
                    (0..10)
                        .map(|index| vec![index, index + 10])
                        .collect::<Vec<_>>()
                );
                let runtime = runtime_plan(&plan);
                assert_eq!(runtime.lanes.len(), 20);
                assert_eq!(runtime.helpers.len(), 10);
                assert_eq!(runtime.max_threads, 30);
            }

            #[test]
            fn exact_splits_preserve_io_on_a_two_numa_host() {
                let mut hardware = topology(144, None);
                for cpu in &mut hardware.cpus {
                    cpu.numa_node = Some(cpu.cpu / 72);
                }
                for helpers in [10, 20] {
                    let mut config = Config::from_lookup(|name| {
                        Ok(match name {
                            "RACER_CLUSTER_ID" => {
                                Some("00000000-0000-4000-8000-000000000001".into())
                            }
                            "RACER_CONTROL_ENDPOINT" => Some("https://control.example".into()),
                            "RACER_ENABLE_RDMA" => Some("false".into()),
                            _ => None,
                        })
                    })
                    .unwrap();
                    config.io_workers = Some(20);
                    config.crypto_helpers = Some(helpers);
                    config.max_threads = 20 + helpers;
                    let plan = AffinityPlan::from_topology(&config, hardware.clone(), &[]).unwrap();
                    assert_eq!(plan.pairs.len(), 20);
                    assert_eq!(plan.crypto_groups().len(), helpers);
                    for (index, pair) in plan.pairs.iter().enumerate() {
                        assert_eq!(pair.worker, WorkerId(index as u16));
                        assert_eq!(pair.io.cpu, index);
                        assert_eq!(pair.crypto.cpu, 20 + index % helpers);
                    }
                    let runtime = runtime_plan(&plan);
                    // Every helper serves all lanes of its NUMA share, so the
                    // union covers each lane at least once.
                    let lanes = runtime
                        .helpers
                        .iter()
                        .flat_map(|h| h.lanes.iter().copied())
                        .collect::<std::collections::BTreeSet<_>>();
                    assert_eq!(lanes, (0..20).collect());
                }
            }

            #[test]
            fn exact_placement_rejects_insufficient_or_unknown_local_capacity() {
                use crate::affinity::place_exact;
                assert!(place_exact(topology(72, None), 30, 20, 20, false).is_err());
                assert!(place_exact(topology(39, None), 40, 20, 20, false).is_err());
                assert!(place_exact(topology(72, Some((39, 1))), 40, 20, 20, false).is_err());
                let mut unknown = topology(72, None);
                for cpu in &mut unknown.cpus {
                    cpu.numa_node = None;
                }
                assert!(place_exact(unknown, 40, 20, 20, false).is_err());
                let mut split = topology(100, None);
                for cpu in &mut split.cpus {
                    cpu.numa_node = Some(usize::from(cpu.cpu >= 20));
                }
                // Spilling to a second node keeps every helper local to its lanes.
                let plan = place_exact(split, 40, 20, 20, false).unwrap();
                assert_eq!(plan.len(), 20);
                assert!(plan.iter().all(|p| p.lane.numa_node == p.helper.numa_node));
                let mut duplicate = topology(72, None);
                duplicate.cpus[1].cpu = 0;
                assert!(place_exact(duplicate, 40, 20, 20, false).is_err());
            }

            #[test]
            fn exact_smt_requires_opt_in_and_keeps_io_on_distinct_cores() {
                use crate::affinity::place_exact;
                let mut hardware = topology(8, None);
                for cpu in &mut hardware.cpus {
                    cpu.core = cpu.cpu % 4;
                }
                assert!(place_exact(hardware.clone(), 8, 4, 4, false).is_err());
                let plan = place_exact(hardware, 8, 4, 4, true).unwrap();
                for (index, pair) in plan.iter().enumerate() {
                    assert_eq!(pair.lane.cpu, index);
                    assert_eq!(pair.helper.cpu, index + 4);
                }
            }

            #[test]
            fn exact_nic_preference_selects_nic_node_then_spills_locally() {
                use crate::affinity::place_exact;
                let mut hardware = topology(16, None);
                for cpu in &mut hardware.cpus {
                    cpu.numa_node = Some(cpu.cpu / 8);
                }
                hardware.nics.push(NicLocality {
                    device: "nic1".into(),
                    numa_node: Some(1),
                });
                let plan = place_exact(hardware.clone(), 8, 4, 4, false).unwrap();
                for (index, pair) in plan.iter().enumerate() {
                    assert_eq!(pair.lane.cpu, index + 8);
                    assert_eq!(pair.helper.cpu, index + 12);
                    assert_eq!(pair.nic.as_ref().unwrap().device, "nic1");
                }
                // Too few NIC-local CPUs: spill to node 0, helpers stay local.
                hardware.cpus.retain(|cpu| cpu.cpu < 12);
                let plan = place_exact(hardware, 8, 4, 4, false).unwrap();
                assert_eq!(plan.len(), 4);
                assert!(plan.iter().all(|p| p.lane.numa_node == p.helper.numa_node));
            }

            #[test]
            fn uneven_numa_nodes_never_borrow_crypto_and_quota_is_global() {
                for sizes in [
                    vec![1, 1],
                    vec![1, 7],
                    vec![2, 5, 9],
                    vec![4, 4],
                    vec![1, 1, 1],
                ] {
                    let mut hardware = topology(sizes.iter().sum(), None);
                    let mut offset = 0;
                    for (node, size) in sizes.iter().enumerate() {
                        for cpu in &mut hardware.cpus[offset..offset + size] {
                            cpu.numa_node = Some(node);
                        }
                        offset += size;
                    }
                    for quota in [None, Some((1, 2)), Some((3, 1)), Some((7, 1))] {
                        let mut hardware = hardware.clone();
                        hardware.quota = quota.map(|(q, p)| CpuQuota {
                            quota: NonZeroU64::new(q).unwrap(),
                            period: NonZeroU64::new(p).unwrap(),
                        });
                        let capacity = quota
                            .map_or(offset, |(q, p)| (q / p).max(1) as usize)
                            .min(offset);
                        let plan = AffinityPlan::place(usize::MAX, hardware, &[]).unwrap();
                        assert!(
                            plan.pairs
                                .iter()
                                .all(|pair| pair.io.numa_node == pair.crypto.numa_node)
                        );
                        let assigned = plan
                            .pairs
                            .iter()
                            .flat_map(|pair| [pair.io.cpu, pair.crypto.cpu])
                            .collect::<BTreeSet<_>>();
                        assert_eq!(assigned.len(), capacity);
                        for group in plan.crypto_groups() {
                            assert!(group.iter().all(|index| plan.pairs[*index].crypto.cpu
                                == plan.pairs[group[0]].crypto.cpu));
                        }
                    }
                }
            }

            #[test]
            fn explicit_caps_bound_execution_threads_even_with_singleton_numa_nodes() {
                for sizes in [vec![1, 1, 1], vec![1, 8], vec![4, 5], vec![8, 1]] {
                    for cap in 2..=12 {
                        let mut hardware = topology(sizes.iter().sum(), None);
                        let mut offset = 0;
                        for (node, size) in sizes.iter().enumerate() {
                            for cpu in &mut hardware.cpus[offset..offset + size] {
                                cpu.numa_node = Some(node);
                            }
                            offset += size;
                        }
                        let plan = AffinityPlan::place(cap, hardware, &[]).unwrap();
                        assert!(!plan.pairs.is_empty());
                        assert!(plan.pairs.len() + plan.crypto_groups().len() <= cap);
                        assert!(
                            plan.pairs
                                .iter()
                                .all(|pair| pair.io.numa_node == pair.crypto.numa_node)
                        );
                    }
                }
                let plan = AffinityPlan::place(usize::MAX, topology(300, None), &[]).unwrap();
                assert_eq!(plan.pairs.len(), 200);
                assert_eq!(plan.crypto_groups().len(), 100);
            }

            #[test]
            fn crypto_groups_are_cpu_sorted_and_reduction_rebalances_locally() {
                let mut hardware = topology(16, None);
                for cpu in &mut hardware.cpus {
                    cpu.numa_node = Some(cpu.cpu / 8);
                }
                let mut plan = AffinityPlan::place(usize::MAX, hardware, &[]).unwrap();
                assert_eq!(
                    plan.crypto_groups(),
                    vec![
                        vec![0, 3],
                        vec![1, 4],
                        vec![2],
                        vec![5, 8],
                        vec![6, 9],
                        vec![7]
                    ]
                );
                plan.reduce_workers(7);
                assert_eq!(
                    plan.crypto_groups(),
                    vec![vec![0, 3], vec![1, 4], vec![2], vec![5, 6]]
                );
                assert!(
                    plan.pairs
                        .iter()
                        .all(|pair| pair.io.numa_node == pair.crypto.numa_node)
                );
                plan.reduce_workers(2);
                assert_eq!(plan.crypto_groups(), vec![vec![0, 1]]);
                plan.pairs.reverse();
                assert_eq!(plan.crypto_groups(), vec![vec![0, 1]]);
            }

            #[test]
            fn sizing_always_budgets_full_pairs_including_single_cpu() {
                for (cap, cores, expected) in [
                    (8, 1, 1),
                    (8, 2, 1),
                    (8, 3, 2),
                    (8, 7, 5),
                    (7, 8, 5),
                    (3, 8, 2),
                    (2, 1, 1),
                ] {
                    assert_eq!(pair_count(cap, &topology(cores, None)), Ok(expected));
                }
                assert_eq!(pair_count(DEFAULT_MAX_THREADS, &topology(64, None)), Ok(43));
                assert_eq!(
                    pair_count(1, &topology(4, None)),
                    Err(Error::InvalidConfiguration)
                );
                assert_eq!(
                    pair_count(8, &topology(0, None)),
                    Err(Error::InvalidConfiguration)
                );
            }

            #[test]
            fn effective_quota_and_physical_cores_limit_pairs() {
                for (quota, period, expected) in
                    [(1, 2, 1), (3, 1, 2), (7, 2, 2), (4, 1, 3), (9, 1, 5)]
                {
                    assert_eq!(
                        pair_count(8, &topology(16, Some((quota, period)))),
                        Ok(expected)
                    );
                }
                let mut smt = topology(8, None);
                for cpu in &mut smt.cpus {
                    cpu.core /= 2;
                }
                assert_eq!(pair_count(8, &smt), Ok(3));
                // Core zero on different packages is not an SMT sibling.
                for cpu in &mut smt.cpus {
                    cpu.package = cpu.cpu;
                    cpu.core = 0;
                }
                assert_eq!(pair_count(8, &smt), Ok(5));
            }

            #[test]
            fn smt_places_four_unique_pairs_and_preserves_default_physical_policy() {
                let mut hardware = topology(8, None);
                for cpu in &mut hardware.cpus {
                    cpu.core %= 4;
                }
                let physical = AffinityPlan::place(
                    8,
                    EffectiveTopology {
                        cpus: hardware.cpus.clone(),
                        quota: None,
                        nics: vec![],
                    },
                    &[],
                )
                .unwrap();
                assert_eq!(
                    physical
                        .pairs
                        .iter()
                        .map(|p| (p.io.cpu, p.crypto.cpu))
                        .collect::<Vec<_>>(),
                    vec![(0, 3), (1, 3), (2, 3)]
                );
                let plan = AffinityPlan::place_with_policy(8, hardware, &[], true).unwrap();
                assert_eq!(
                    plan.pairs
                        .iter()
                        .map(|p| (p.io.cpu, p.crypto.cpu))
                        .collect::<Vec<_>>(),
                    vec![(0, 5), (1, 6), (2, 7), (3, 5), (4, 6)]
                );
                assert_eq!(plan.max_threads, 8);
            }

            #[test]
            fn smt_sizing_honors_quotas_caps_and_complete_unique_pairs() {
                for (cap, logical, quota, expected) in [
                    (8, 8, None, 5),
                    (8, 64, None, 5),
                    (7, 8, None, 5),
                    (8, 7, None, 5),
                    (8, 3, None, 2),
                    (2, 8, None, 1),
                    (8, 8, Some((7, 2)), 2),
                    (8, 8, Some((4, 1)), 3),
                    (8, 8, Some((7, 1)), 5),
                    (8, 8, Some((1, 2)), 1),
                ] {
                    let mut hardware = topology(logical, quota);
                    for cpu in &mut hardware.cpus {
                        cpu.core /= 2;
                    }
                    let plan = AffinityPlan::place_with_policy(cap, hardware, &[], true).unwrap();
                    assert_eq!(plan.pairs.len(), expected);
                    let assigned = plan
                        .pairs
                        .iter()
                        .flat_map(|p| [p.io.cpu, p.crypto.cpu])
                        .collect::<BTreeSet<_>>();
                    let capacity = quota.map_or(logical, |(q, p)| (q / p).max(1) as usize);
                    assert_eq!(assigned.len(), logical.min(cap).min(capacity));
                    assert!(plan.pairs.len() + plan.crypto_groups().len() <= cap);
                    assert!(assigned.iter().all(|cpu| *cpu < logical));
                }
                for (cap, logical) in [(1, 8), (8, 0)] {
                    assert!(
                        AffinityPlan::place_with_policy(cap, topology(logical, None), &[], true)
                            .is_err()
                    );
                }
                let mut duplicate = topology(8, None);
                duplicate.cpus[7].cpu = 0;
                assert!(AffinityPlan::place_with_policy(8, duplicate, &[], true).is_err());
            }

            #[test]
            fn smt_irregular_cpuset_reserves_reactors_and_siblings_before_fallback() {
                // Sparse allowed IDs, package-local core IDs, missing siblings, and a
                // four-way SMT core. Only the online/affinity/cpuset intersection is input.
                let cpus = [
                    (2, 0, 0),
                    (8, 1, 0),
                    (10, 0, 2),
                    (14, 1, 2),
                    (18, 0, 2),
                    (22, 0, 2),
                    (26, 0, 2),
                    (30, 1, 2),
                ]
                .map(|(cpu, package, core)| CpuLocation {
                    cpu,
                    package,
                    core,
                    numa_node: Some(package),
                });
                for reverse in [false, true] {
                    let mut allowed = cpus.to_vec();
                    if reverse {
                        allowed.reverse();
                    }
                    let hardware = EffectiveTopology {
                        cpus: allowed,
                        quota: None,
                        nics: vec![
                            NicLocality {
                                device: "eth1".into(),
                                numa_node: Some(1),
                            },
                            NicLocality {
                                device: "eth0".into(),
                                numa_node: Some(0),
                            },
                        ],
                    };
                    let plan = AffinityPlan::place_with_policy(8, hardware, &[], true).unwrap();
                    assert_eq!(
                        plan.pairs
                            .iter()
                            .map(|p| (p.io.cpu, p.crypto.cpu))
                            .collect::<Vec<_>>(),
                        vec![(2, 22), (10, 26), (18, 22), (8, 30), (14, 30)]
                    );
                    for (index, pair) in plan.pairs.iter().enumerate() {
                        assert_eq!(pair.worker, WorkerId(index as u16));
                        assert!(pair.nic.is_some());
                        assert_eq!(pair.io.numa_node, pair.crypto.numa_node);
                    }
                }
                // All subsets model irregular allowed intersections, including SMT-only
                // cpusets. No rejected/offline CPU may be introduced to complete a pair.
                for mask in 0u16..256 {
                    let allowed = cpus
                        .iter()
                        .enumerate()
                        .filter(|(i, _)| mask & (1 << i) != 0)
                        .map(|(_, cpu)| cpu.clone())
                        .collect::<Vec<_>>();
                    let ids = allowed.iter().map(|cpu| cpu.cpu).collect::<BTreeSet<_>>();
                    let result = AffinityPlan::place_with_policy(
                        8,
                        EffectiveTopology {
                            cpus: allowed,
                            quota: None,
                            nics: vec![],
                        },
                        &[],
                        true,
                    );
                    if ids.is_empty() {
                        assert!(result.is_err());
                        continue;
                    }
                    let plan = result.unwrap();
                    let assigned = plan
                        .pairs
                        .iter()
                        .flat_map(|p| [p.io.cpu, p.crypto.cpu])
                        .collect::<BTreeSet<_>>();
                    assert_eq!(assigned.len(), ids.len());
                    assert!(assigned.is_subset(&ids));
                    let reactor_cores = plan
                        .pairs
                        .iter()
                        .map(|p| (p.io.package, p.io.core))
                        .collect::<HashSet<_>>();
                    let cores = cpus
                        .iter()
                        .filter(|cpu| ids.contains(&cpu.cpu))
                        .map(|cpu| (cpu.package, cpu.core))
                        .collect::<HashSet<_>>();
                    assert!(reactor_cores.len() <= cores.len());
                    assert!(
                        plan.pairs
                            .iter()
                            .all(|pair| pair.io.numa_node == pair.crypto.numa_node)
                    );
                    for node in [Some(0), Some(1)] {
                        let local_cores = cores
                            .iter()
                            .filter(|(package, _)| Some(*package) == node)
                            .count();
                        let local_reactors = plan
                            .pairs
                            .iter()
                            .filter(|pair| pair.io.numa_node == node)
                            .count();
                        let distinct = reactor_cores
                            .iter()
                            .filter(|(package, _)| Some(*package) == node)
                            .count();
                        assert_eq!(distinct, local_reactors.min(local_cores));
                    }
                }
            }

            #[test]
            fn placement_prefers_distinct_nic_local_cores_and_rejects_duplicates() {
                let mut hardware = topology(8, None);
                for cpu in &mut hardware.cpus {
                    cpu.numa_node = Some(cpu.cpu / 4);
                }
                hardware.nics.push(NicLocality {
                    device: "eth0".into(),
                    numa_node: Some(1),
                });
                let plan = AffinityPlan::place(4, hardware, &[]).unwrap();
                assert_eq!(plan.pairs[0].io.cpu, 4);
                assert_eq!(plan.pairs[0].crypto.cpu, 7);
                assert_eq!(plan.pairs[1].io.cpu, 5);
                assert_eq!(plan.pairs[1].crypto.cpu, 7);
                let mut duplicate = topology(2, None);
                duplicate.cpus[1].cpu = 0;
                assert!(AffinityPlan::place(4, duplicate, &[]).is_err());
                let mut mismatch = topology(2, None);
                mismatch.nics.push(NicLocality {
                    device: "eth0".into(),
                    numa_node: Some(1),
                });
                assert!(
                    AffinityPlan::place(4, mismatch, &[]).unwrap().pairs[0]
                        .nic
                        .is_none()
                );
            }

            #[test]
            fn actual_affinity_is_applied_on_the_calling_thread() {
                std::thread::spawn(|| {
                    let allowed = current_cpus().unwrap();
                    let cpu = *allowed.first().unwrap();
                    pin_cpu(cpu).unwrap();
                    let discovered = EffectiveTopology::discover().unwrap();
                    let plan = AffinityPlan::place_with_policy(8, discovered, &[], true).unwrap();
                    assert_eq!(plan.pairs.len(), 1);
                    assert_eq!(plan.pairs[0].io.cpu, plan.pairs[0].crypto.cpu);
                    set_cpus(&allowed).unwrap();
                })
                .join()
                .unwrap();
            }
        }
    }
    mod shared_tests {
        use super::*;
        use crate::admission::ResourceClass;
        use crate::memory::BufferPool;
        use crate::model::*;
        use crate::security::CryptoInput;
        use crate::security::CryptoOutput;
        use crate::security::PageCryptoEngine;
        use racer_crypto::identity::KeyPurpose;
        use racer_crypto::identity::Keyring;
        use std::sync::atomic::AtomicBool;
        use std::sync::atomic::AtomicUsize;
        use std::sync::atomic::Ordering;

        #[derive(Default)]
        struct Observed {
            events: Mutex<Vec<(u16, &'static str, thread::ThreadId)>>,
            polls: Mutex<Vec<u16>>,
            submitted: AtomicUsize,
            release: AtomicBool,
            io_draining: AtomicUsize,
            shutdown: AtomicUsize,
            completed: AtomicUsize,
            crypto_builds: AtomicUsize,
        }
        impl Observed {
            fn event(&self, worker: WorkerId, name: &'static str) {
                self.events
                    .lock()
                    .unwrap()
                    .push((worker.0, name, thread::current().id()));
            }
        }

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Failure {
            None,
            BuildCrypto,
            StartCrypto,
            PendingStart,
            BuildIo,
            StartIo,
            PollCrypto,
            DrainCrypto,
            ShutdownCrypto,
        }

        struct Factory {
            observed: Arc<Observed>,
            failure: Failure,
            jobs: bool,
            roundtrip: bool,
            cpu: usize,
            second_crypto_cpu: usize,
            fail_worker: Option<u16>,
        }

        fn fixture(cap: usize, failure: Failure, jobs: bool) -> (AffinityPlan, Factory) {
            let plan = colocated_plan(cap, 2);
            let cpu = plan.pairs[0].io.cpu;
            (
                plan,
                Factory {
                    observed: Arc::new(Observed::default()),
                    failure,
                    jobs,
                    roundtrip: false,
                    cpu,
                    second_crypto_cpu: cpu,
                    fail_worker: Some(0),
                },
            )
        }

        impl FaultRecipe for Factory {
            fn limits(&self) -> Limits {
                let mut limits = crate::test_support::cluster::config(false).limits;
                limits.queue_entries = NonZeroUsize::new(4).unwrap();
                limits
            }
            fn build(
                &self,
                worker: WorkerId,
                runtime: WorkerRuntime,
            ) -> Result<Box<dyn Service<RequestScope>>> {
                assert_eq!(
                    current_cpus().unwrap(),
                    std::collections::BTreeSet::from([self.cpu])
                );
                self.observed.event(worker, "io-build");
                if worker.0 == 1 && self.failure == Failure::BuildIo {
                    return Err(Error::InvalidRequest);
                }
                Ok(Box::new(Io {
                    worker,
                    runtime,
                    observed: self.observed.clone(),
                    keys: crate::test_support::security::keys(&racer_io::Env::host()),
                    failure: self.failure,
                    jobs: self.jobs,
                    roundtrip: self.roundtrip,
                }))
            }
            fn build_crypto(
                &self,
                worker: WorkerId,
                runtime: CryptoRuntime,
            ) -> Result<Box<dyn Service<RequestScope>>> {
                let cpu = if worker.0 == 1 {
                    self.second_crypto_cpu
                } else {
                    self.cpu
                };
                assert_eq!(
                    current_cpus().unwrap(),
                    std::collections::BTreeSet::from([cpu])
                );
                self.observed.event(worker, "crypto-build");
                if self.fail_worker == Some(worker.0) && self.failure == Failure::BuildCrypto {
                    return Err(Error::Unauthorized);
                }
                self.observed.crypto_builds.fetch_add(1, Ordering::SeqCst);
                let engine: Box<dyn Service<RequestScope>> =
                    Box::new(PageCryptoEngine::new(runtime));
                Ok(Box::new(Engine {
                    worker,
                    engine: Some(engine),
                    observed: self.observed.clone(),
                    failure: self.failure,
                    fail_worker: self.fail_worker,
                    local: Rc::new(thread::current().id()),
                    steady: std::cell::Cell::new(true),
                }))
            }
        }

        struct Io {
            worker: WorkerId,
            runtime: WorkerRuntime,
            observed: Arc<Observed>,
            keys: Keyring,
            failure: Failure,
            jobs: bool,
            roundtrip: bool,
        }

        impl Io {
            fn input(&self) -> CryptoInput {
                let cache = CacheId(crate::test_support::security::CACHE.into());
                CryptoInput::Encrypt {
                    page_size: racer_wire::object::PageSize::DEFAULT,
                    page: PageId {
                        version: ObjectVersion {
                            object: ObjectId {
                                cache: cache.clone(),
                                key: CacheKey([0; 32]),
                            },
                            etag: StrongEtag::test_value("v1"),
                        },
                        number: PageNumber(0),
                    },
                    plaintext: BufferPool::new(self.runtime.admission.clone())
                        .plaintext(
                            self.runtime
                                .admission
                                .reserve(Some(&cache), ResourceClass::Plaintext, 1)
                                .unwrap(),
                            1,
                        )
                        .unwrap(),
                    ciphertext: crate::memory::fixture_encrypt_output(
                        &self.runtime.admission,
                        self.runtime
                            .admission
                            .reserve(Some(&cache), ResourceClass::Ciphertext, 17)
                            .unwrap(),
                    ),
                }
            }
        }

        impl Service<RequestScope> for Io {
            fn start<'a>(&'a mut self, scope: &'a RequestScope) -> Operation<'a, ()> {
                Box::pin(async move {
                    self.observed.event(self.worker, "io-start");
                    if self.roundtrip {
                        let cache = CacheId(crate::test_support::security::CACHE.into());
                        let key = self.keys.active(&cache, KeyPurpose::Page)?;
                        let CryptoOutput::Encrypted(plain, ciphertext) = self
                            .runtime
                            .crypto
                            .execute(self.input(), key, scope)
                            .await?
                        else {
                            panic!("encrypted output")
                        };
                        drop(plain);
                        let key = self.keys.active(&cache, KeyPurpose::Page)?;
                        let input = CryptoInput::Decrypt {
                            ciphertext,
                            plaintext: crate::memory::fixture_plaintext(
                                &self.runtime.admission,
                                Some(&cache),
                                &[0; 1],
                            ),
                        };
                        let CryptoOutput::Decrypted(plain, _) =
                            self.runtime.crypto.execute(input, key, scope).await?
                        else {
                            panic!("decrypted output")
                        };
                        assert_eq!(plain.bytes(), &[0]);
                        self.observed.completed.fetch_add(1, Ordering::SeqCst);
                    }
                    if self.jobs {
                        // Submit several real AEAD jobs, abandoning delivery while their
                        // bounded queue permits and allocations remain in flight.
                        for _ in 0..4 {
                            let key = self
                                .keys
                                .active(
                                    &CacheId(crate::test_support::security::CACHE.into()),
                                    KeyPurpose::Page,
                                )
                                .unwrap();
                            let mut operation =
                                self.runtime.crypto.execute(self.input(), key, scope);
                            assert!(
                                operation
                                    .as_mut()
                                    .poll(&mut Context::from_waker(futures::task::noop_waker_ref()))
                                    .is_pending()
                            );
                            drop(operation);
                            self.observed.submitted.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                    if self.worker.0 == 1 && self.failure == Failure::StartIo {
                        Err(Error::InvalidRequest)
                    } else {
                        Ok(())
                    }
                })
            }
            fn poll_budgeted(&mut self, _: &mut Context<'_>, _: usize) -> Result<()> {
                Ok(())
            }
            fn stop_admission(&mut self) -> Result<()> {
                self.observed.event(self.worker, "io-stop");
                Ok(())
            }
            fn drain<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
                Box::pin(async move {
                    self.observed.event(self.worker, "io-drain");
                    self.observed.io_draining.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            }
            fn shutdown<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
                Box::pin(async move {
                    assert_eq!(self.runtime.crypto.outstanding(), 0);
                    assert_eq!(self.runtime.admission.used(ResourceClass::Plaintext), 0);
                    assert_eq!(self.runtime.admission.used(ResourceClass::Ciphertext), 0);
                    self.observed.event(self.worker, "io-shutdown");
                    Ok(())
                })
            }
        }

        struct Engine {
            worker: WorkerId,
            // Observe the concrete native/page service from outside, including destruction.
            engine: Option<Box<dyn Service<RequestScope>>>,
            observed: Arc<Observed>,
            failure: Failure,
            fail_worker: Option<u16>,
            local: Rc<thread::ThreadId>,
            // Fairness sampling covers steady-state passes only. The drain phase
            // does not poll the service and the fence phase polls it after a
            // completed drain, so counting those would report passes that did not
            // grant a page or that occur outside the shared steady state.
            steady: std::cell::Cell<bool>,
        }
        impl Drop for Engine {
            fn drop(&mut self) {
                assert_eq!(*self.local, thread::current().id());
                drop(self.engine.take());
                self.observed.event(self.worker, "crypto-drop");
            }
        }
        impl Service<RequestScope> for Engine {
            fn register_driver(&self, waker: &Waker) {
                self.engine.as_ref().unwrap().register_driver(waker);
            }
            fn start<'a>(&'a mut self, scope: &'a RequestScope) -> Operation<'a, ()> {
                Box::pin(async move {
                    std::future::poll_fn(|_| {
                        if self.fail_worker == Some(self.worker.0) {
                            if self.failure == Failure::StartCrypto {
                                return Poll::Ready(Err(Error::Unauthorized));
                            }
                            if self.failure == Failure::PendingStart {
                                return Poll::Pending;
                            }
                        }
                        self.observed.event(self.worker, "crypto-start");
                        Poll::Ready(Ok(()))
                    })
                    .await?;
                    self.engine.as_mut().unwrap().start(scope).await
                })
            }
            fn poll_budgeted(&mut self, cx: &mut Context<'_>, budget: usize) -> Result<()> {
                assert_eq!(*self.local, thread::current().id());
                assert_eq!(budget, 1, "one page per shard per pass");
                if self.steady.get() {
                    let mut polls = self.observed.polls.lock().unwrap();
                    if polls.len() < 128 {
                        polls.push(self.worker.0);
                    }
                }
                // Retain outstanding jobs until tests request release or drain begins.
                if self.observed.release.load(Ordering::SeqCst)
                    || self.observed.io_draining.load(Ordering::SeqCst) > 0
                {
                    self.engine.as_mut().unwrap().poll_budgeted(cx, budget)?;
                }
                if self.fail_worker == Some(self.worker.0) && self.failure == Failure::PollCrypto {
                    Err(Error::Io)
                } else {
                    Ok(())
                }
            }
            fn drain<'a>(&'a mut self, scope: &'a RequestScope) -> Operation<'a, ()> {
                // The steady-state poll_fn has finished; later poll_budgeted
                // calls belong to the fence phase and are not fairness passes.
                self.steady.set(false);
                Box::pin(async move {
                    self.observed.event(self.worker, "crypto-drain");
                    self.engine.as_mut().unwrap().drain(scope).await?;
                    if self.fail_worker == Some(self.worker.0)
                        && self.failure == Failure::DrainCrypto
                    {
                        Err(Error::Io)
                    } else {
                        Ok(())
                    }
                })
            }
            fn shutdown<'a>(&'a mut self, scope: &'a RequestScope) -> Operation<'a, ()> {
                Box::pin(async move {
                    self.observed.event(self.worker, "crypto-shutdown");
                    self.observed.shutdown.fetch_add(1, Ordering::SeqCst);
                    // Independent helper threads may shut down in any order; wait
                    // only for every helper service that was built.
                    std::future::poll_fn(|cx| {
                        let expected = self.observed.crypto_builds.load(Ordering::SeqCst);
                        if self.observed.shutdown.load(Ordering::SeqCst) >= expected {
                            Poll::Ready(())
                        } else {
                            cx.waker().wake_by_ref();
                            Poll::Pending
                        }
                    })
                    .await;
                    self.engine.as_mut().unwrap().shutdown(scope).await?;
                    if self.fail_worker == Some(self.worker.0)
                        && self.failure == Failure::ShutdownCrypto
                    {
                        Err(Error::Io)
                    } else {
                        Ok(())
                    }
                })
            }
        }

        fn scope() -> RequestScope {
            RequestScope::host(RequestId([7; 16]), Instant::now() + Duration::from_secs(3)).unwrap()
        }

        #[test]
        fn two_io_share_one_actual_crypto_thread_and_drain_outstanding_jobs() {
            let env = racer_io::Env::host();
            let (plan, factory) = fixture(4, Failure::None, true);
            let observed = factory.observed.clone();
            let mut group = WorkerGroup::new(plan, env.ctx.clone());
            let scope = scope();
            group.start_recipe(Arc::new(factory), &scope).unwrap();
            assert_eq!(
                group.runtime.stats().coordinators,
                1,
                "one coordinator owns the scoped workers"
            );
            assert_eq!(group.runtime.stats().total, 3);
            assert_eq!(group.runtime.stats().ready, 3);
            assert_eq!(observed.submitted.load(Ordering::SeqCst), 8);
            group.drain(&scope).unwrap();
            assert_eq!(group.runtime.stats().drained, 3);
            group.shutdown(&scope).unwrap();
            group.join().unwrap();
            assert_eq!(group.runtime.stats().done, 3);
            let events = observed.events.lock().unwrap();
            let thread_for = |worker, name| {
                events
                    .iter()
                    .find(|(id, event, _)| *id == worker && *event == name)
                    .unwrap()
                    .2
            };
            // One identical crypto helper serves both lanes.
            let crypto = thread_for(0, "crypto-build");
            assert_eq!(
                events
                    .iter()
                    .filter(|(_, event, _)| *event == "crypto-build")
                    .count(),
                1
            );
            assert_ne!(crypto, thread_for(0, "io-build"));
            assert_ne!(crypto, thread_for(1, "io-build"));
            assert_ne!(thread_for(0, "io-build"), thread_for(1, "io-build"));
            assert_eq!(crypto, thread_for(0, "crypto-drop"));
            let crypto_position = |name| {
                events
                    .iter()
                    .position(|(_, event, _)| *event == name)
                    .unwrap()
            };
            let io_position = |worker, name| {
                events
                    .iter()
                    .position(|(id, event, _)| *id == worker && *event == name)
                    .unwrap()
            };
            assert!(crypto_position("crypto-start") < io_position(0, "io-build"));
            for worker in 0..2 {
                assert!(io_position(worker, "io-drain") < crypto_position("crypto-drain"));
            }
            assert!(crypto_position("crypto-drain") < crypto_position("crypto-shutdown"));
            assert!(crypto_position("crypto-shutdown") < crypto_position("crypto-drop"));
            assert!(
                !observed.polls.lock().unwrap().is_empty(),
                "the shared helper granted pages"
            );
        }

        #[test]
        fn shared_crypto_borrowed_run_counts_caller_and_restores_affinity() {
            let env = racer_io::Env::host();
            let (plan, factory) = fixture(3, Failure::None, true);
            let mut group = WorkerGroup::new(plan, env.ctx.clone());
            let before = current_cpus().unwrap();
            let mut scope = scope();
            // Leave startup enough room under concurrent builds: this scenario checks
            // deadline-driven teardown after all eight jobs, not startup latency.
            scope.deadline = racer_io::deadline::Deadline(Instant::now() + Duration::from_secs(1));
            assert_eq!(
                group.run_recipe_with_scope(&factory, &scope),
                Err(Error::DeadlineExceeded)
            );
            assert_eq!(current_cpus().unwrap(), before);
            assert_eq!(group.runtime.stats().done, 3);
            assert_eq!(factory.observed.submitted.load(Ordering::SeqCst), 8);
            let (plan, factory) = fixture(3, Failure::None, false);
            assert_eq!(
                WorkerGroup::new(plan, env.ctx.clone()).start_recipe(Arc::new(factory), &scope),
                Err(Error::InvalidConfiguration)
            );
        }

        #[test]
        fn partial_group_build_start_and_pending_start_failures_teardown_every_built_service() {
            let env = racer_io::Env::host();
            for failure in [
                Failure::BuildCrypto,
                Failure::StartCrypto,
                Failure::PendingStart,
                Failure::BuildIo,
                Failure::StartIo,
            ] {
                for borrowed in [false, true] {
                    let (plan, factory) = fixture(if borrowed { 3 } else { 4 }, failure, true);
                    let observed = factory.observed.clone();
                    let mut group = WorkerGroup::new(plan, env.ctx.clone());
                    let mut scope = scope();
                    if failure == Failure::PendingStart {
                        scope.deadline = racer_io::deadline::Deadline(
                            Instant::now() + Duration::from_millis(30),
                        );
                    }
                    let expected = match failure {
                        Failure::PendingStart => Error::DeadlineExceeded,
                        Failure::BuildIo | Failure::StartIo => Error::InvalidRequest,
                        _ => Error::Unauthorized,
                    };
                    let result = if borrowed {
                        group.run_recipe_with_scope(&factory, &scope)
                    } else {
                        group.start_recipe(Arc::new(factory), &scope)
                    };
                    assert_eq!(result, Err(expected));
                    assert_eq!(group.runtime.stats().done, 3);
                    let events = observed.events.lock().unwrap();
                    let built_helpers = u16::from(failure != Failure::BuildCrypto);
                    for id in 0..built_helpers {
                        assert!(
                            events
                                .iter()
                                .any(|(worker, event, _)| *worker == id
                                    && *event == "crypto-shutdown")
                        );
                        assert!(
                            events
                                .iter()
                                .any(|(worker, event, _)| *worker == id && *event == "crypto-drop")
                        );
                    }
                }
            }
        }

        #[test]
        fn shared_crypto_errors_do_not_skip_sibling_drain_or_shutdown() {
            let env = racer_io::Env::host();
            for failure in [
                Failure::PollCrypto,
                Failure::DrainCrypto,
                Failure::ShutdownCrypto,
            ] {
                let (plan, factory) = fixture(4, failure, false);
                let observed = factory.observed.clone();
                let mut group = WorkerGroup::new(plan, env.ctx.clone());
                let scope = scope();
                let started = group.start_recipe(Arc::new(factory), &scope);
                if failure == Failure::PollCrypto {
                    // The poll error may race the parent's readiness observation.
                    assert!(started == Ok(()) || started == Err(Error::Io));
                } else {
                    started.unwrap();
                }
                let _ = group.drain(&scope);
                let _ = group.shutdown(&scope);
                assert_eq!(group.join(), Err(Error::Io));
                assert_eq!(group.runtime.stats().done, 3);
                assert_eq!(observed.shutdown.load(Ordering::SeqCst), 1);
            }
        }

        #[test]
        fn shared_services_deliver_independent_real_encrypt_decrypt_results() {
            let env = racer_io::Env::host();
            let (plan, mut factory) = fixture(4, Failure::None, false);
            factory.roundtrip = true;
            let observed = factory.observed.clone();
            observed.release.store(true, Ordering::SeqCst);
            let mut group = WorkerGroup::new(plan, env.ctx.clone());
            let scope = scope();
            group.start_recipe(Arc::new(factory), &scope).unwrap();
            assert_eq!(observed.completed.load(Ordering::SeqCst), 2);
            group.drain(&scope).unwrap();
            group.shutdown(&scope).unwrap();
            group.join().unwrap();
        }

        #[test]
        fn shared_group_cancellation_during_live_jobs_fences_before_join() {
            let env = racer_io::Env::host();
            let (plan, factory) = fixture(4, Failure::None, true);
            let mut group = WorkerGroup::new(plan, env.ctx.clone());
            let scope = scope();
            group.start_recipe(Arc::new(factory), &scope).unwrap();
            scope.cancel().unwrap();
            // A canceled drain wait may return immediately, but join must still run the
            // real crypto engines and fence every abandoned accepted job.
            let drained = group.drain(&scope);
            assert!(drained == Err(Error::Canceled) || drained == Ok(()));
            group.join().unwrap();
            assert_eq!(group.runtime.stats().done, 3);
        }

        #[test]
        fn pending_shard_start_does_not_block_ready_sibling_crypto_work() {
            let env = racer_io::Env::host();
            let allowed = current_cpus().unwrap();
            let Some(&second_cpu) = allowed.iter().nth(1) else {
                return;
            };
            let (mut plan, mut factory) = fixture(5, Failure::PendingStart, false);
            // Keep the ready helper and the pending helper on separate NUMA
            // shares so lane 0 only waits for its own helper.
            plan.pairs[0].crypto.numa_node = Some(0);
            plan.pairs[1].crypto.numa_node = Some(1);
            plan.pairs[1].crypto.cpu = second_cpu;
            factory.second_crypto_cpu = second_cpu;
            factory.fail_worker = Some(1);
            factory.roundtrip = true;
            let observed = factory.observed.clone();
            observed.release.store(true, Ordering::SeqCst);
            let mut group = WorkerGroup::new(plan, env.ctx.clone());
            // The startup deadline runs on a virtual clock that expires only
            // after the ready sibling's crypto roundtrip is observed, so a
            // slow host cannot expire it first.
            let clock = racer_io::ctx::VirtualClock::new();
            let scope = RequestScope::with_clock(
                RequestId([7; 16]),
                clock.now() + Duration::from_millis(100),
                clock.clone().into(),
            )
            .unwrap();
            let expire = {
                let observed = observed.clone();
                std::thread::spawn(move || {
                    let watchdog = Instant::now() + Duration::from_secs(30);
                    // Expire regardless after the watchdog; the assertion
                    // below then reports the missing completion.
                    while observed.completed.load(Ordering::SeqCst) == 0
                        && Instant::now() < watchdog
                    {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    clock.advance(Duration::from_millis(100)).unwrap();
                })
            };
            assert_eq!(
                group.start_recipe(Arc::new(factory), &scope),
                Err(Error::DeadlineExceeded)
            );
            expire.join().unwrap();
            assert_eq!(observed.completed.load(Ordering::SeqCst), 1);
            assert_eq!(group.runtime.stats().done, 4);
        }

        #[test]
        fn later_crypto_group_allocation_failure_rolls_back_live_first_group() {
            let env = racer_io::Env::host();
            let allowed = current_cpus().unwrap();
            let Some(&second_cpu) = allowed.iter().nth(1) else {
                return;
            };
            for borrowed in [false, true] {
                // Allocation is transactional across every helper group: neither
                // owned nor borrowed entry points may build even the first service.
                let (mut plan, mut factory) =
                    fixture(if borrowed { 4 } else { 5 }, Failure::BuildCrypto, false);
                plan.pairs[1].crypto.cpu = second_cpu;
                factory.second_crypto_cpu = second_cpu;
                let observed = factory.observed.clone();
                let mut group = WorkerGroup::new(plan, env.ctx.clone());
                let scope = scope();
                let allocator_observed = observed.clone();
                let allocate = move |worker, generation, capacity| {
                    assert!(allocator_observed.events.lock().unwrap().is_empty());
                    if worker == WorkerId(0) {
                        return security::try_pair(worker, generation, capacity);
                    }
                    Err(Error::Overloaded)
                };
                let result = if borrowed {
                    group.run_with_allocator(&factory, &scope, false, allocate)
                } else {
                    group.start_with_allocator(Arc::new(factory), &scope, allocate)
                };
                assert_eq!(result, Err(Error::Overloaded));
                assert_eq!(group.runtime.stats().done, 0);
                assert_eq!(group.runtime.stats().coordinators, 0);
                assert_eq!(current_cpus().unwrap(), allowed);
                let events = observed.events.lock().unwrap();
                assert!(events.is_empty());
            }
        }

        #[test]
        fn distinct_crypto_cpus_create_distinct_execution_threads() {
            let env = racer_io::Env::host();
            let allowed = current_cpus().unwrap();
            let Some(&second_cpu) = allowed.iter().nth(1) else {
                return;
            };
            let (mut plan, mut factory) = fixture(5, Failure::None, false);
            plan.pairs[1].crypto.cpu = second_cpu;
            factory.second_crypto_cpu = second_cpu;
            // Both helpers serve the same NUMA share, so each lists both lanes.
            let helpers = plan.crypto_helpers();
            assert_eq!(helpers.len(), 2);
            assert!(helpers.iter().all(|(_, lanes)| lanes.as_slice() == [0, 1]));
            let observed = factory.observed.clone();
            let mut group = WorkerGroup::new(plan, env.ctx.clone());
            let scope = scope();
            group.start_recipe(Arc::new(factory), &scope).unwrap();
            assert_eq!(group.runtime.stats().coordinators, 1);
            assert_eq!(group.runtime.stats().ready, 4);
            group.drain(&scope).unwrap();
            group.shutdown(&scope).unwrap();
            group.join().unwrap();
            let events = observed.events.lock().unwrap();
            let crypto = events
                .iter()
                .filter(|(_, name, _)| *name == "crypto-build")
                .map(|(_, _, id)| *id)
                .collect::<HashSet<_>>();
            assert_eq!(crypto.len(), 2);
        }
    }

    mod lifecycle {
        use super::*;

        #[test]
        fn factory_and_crypto_runtime_have_cross_thread_bounds() {
            fn sync<T: Sync + ?Sized>() {}
            fn send<T: Send + 'static>() {}
            sync::<dyn crate::lifecycle::Factory<RequestScope>>();
            send::<CryptoRuntime>();
        }

        #[derive(Clone)]
        struct TestFactory {
            events: Arc<Mutex<Vec<&'static str>>>,
            crypto_polls: Arc<std::sync::atomic::AtomicUsize>,
            fail_io: bool,
            fail_crypto: bool,
            stop_on_poll: bool,
            start_delay: Duration,
            cpu: usize,
        }
        struct TestIo {
            factory: TestFactory,
            local: Rc<()>,
            driver: Option<Waker>,
            reporter: Option<FailureReporter<Error>>,
        }
        struct TestCrypto {
            factory: TestFactory,
            _port: Option<CryptoPort>,
        }
        impl TestFactory {
            fn event(&self, event: &'static str) {
                self.events.lock().unwrap().push(event);
            }
        }
        impl FaultRecipe for TestFactory {
            fn build(
                &self,
                _: WorkerId,
                _: WorkerRuntime,
            ) -> Result<Box<dyn Service<RequestScope>>> {
                assert_eq!(
                    current_cpus().unwrap(),
                    std::collections::BTreeSet::from([self.cpu])
                );
                self.event("io-build");
                if self.fail_io {
                    return Err(Error::InvalidRequest);
                }
                Ok(Box::new(TestIo {
                    factory: self.clone(),
                    local: Rc::new(()),
                    driver: None,
                    reporter: None,
                }))
            }
            fn build_crypto(
                &self,
                _: WorkerId,
                runtime: CryptoRuntime,
            ) -> Result<Box<dyn Service<RequestScope>>> {
                assert_eq!(
                    current_cpus().unwrap(),
                    std::collections::BTreeSet::from([self.cpu])
                );
                self.event("crypto-build");
                if self.fail_crypto {
                    return Err(Error::Unauthorized);
                }
                Ok(Box::new(TestCrypto {
                    factory: self.clone(),
                    _port: runtime.port,
                }))
            }
        }
        impl Service<RequestScope> for TestIo {
            fn set_failure_reporter(&mut self, reporter: FailureReporter<Error>) {
                self.reporter = Some(reporter);
            }
            fn start<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
                let ready = Instant::now() + self.factory.start_delay;
                Box::pin(std::future::poll_fn(move |cx| {
                    if Instant::now() < ready {
                        // Models startup waiting on publication; the driver re-polls.
                        cx.waker().wake_by_ref();
                        return Poll::Pending;
                    }
                    self.driver = Some(cx.waker().clone());
                    self.factory.event("io-start");
                    Poll::Ready(Ok(()))
                }))
            }
            fn poll_budgeted(&mut self, cx: &mut Context<'_>, budget: usize) -> Result<()> {
                assert!(
                    self.driver.as_ref().unwrap().will_wake(cx.waker()),
                    "steady-state polling must retain the lifecycle driver waker"
                );
                assert!(budget <= WORK_BUDGET);
                assert_eq!(Rc::strong_count(&self.local), 1);
                if self.factory.stop_on_poll {
                    self.reporter.as_ref().unwrap().request_stop();
                    Err(Error::Canceled)
                } else {
                    Ok(())
                }
            }
            fn stop_admission(&mut self) -> Result<()> {
                self.factory.event("io-stop");
                Ok(())
            }
            fn drain<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
                // The engine must still be running while I/O is draining on one CPU.
                let before = self
                    .factory
                    .crypto_polls
                    .load(std::sync::atomic::Ordering::SeqCst);
                Box::pin(std::future::poll_fn(move |cx| {
                    if self
                        .factory
                        .crypto_polls
                        .load(std::sync::atomic::Ordering::SeqCst)
                        == before
                    {
                        cx.waker().wake_by_ref();
                        return Poll::Pending;
                    }
                    self.factory.event("io-drain");
                    Poll::Ready(Ok(()))
                }))
            }
            fn shutdown<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
                Box::pin(async move {
                    self.factory.event("io-shutdown");
                    Ok(())
                })
            }
        }
        impl Service<RequestScope> for TestCrypto {
            fn register_driver(&self, waker: &Waker) {
                if let Some(port) = &self._port {
                    port.register_driver(waker);
                }
            }
            fn start<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
                Box::pin(async move {
                    self.factory.event("crypto-start");
                    Ok(())
                })
            }
            fn poll_budgeted(&mut self, _: &mut Context<'_>, budget: usize) -> Result<()> {
                assert!(budget <= WORK_BUDGET);
                self.factory
                    .crypto_polls
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }
            /// The I/O drain observes helper polls, so ask to be polled.
            fn wait_timeout(&self, maximum: Duration) -> Duration {
                maximum.min(IDLE_WAIT)
            }
            fn drain<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
                Box::pin(async move {
                    self.factory.event("crypto-drain");
                    Ok(())
                })
            }
            fn shutdown<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
                Box::pin(async move {
                    self.factory.event("crypto-shutdown");
                    Ok(())
                })
            }
        }
        fn fixture(env: &racer_io::Env, max_threads: usize) -> (WorkerGroup, TestFactory) {
            let plan = colocated_plan(max_threads, 1);
            let cpu = plan.pairs[0].io.cpu;
            (
                WorkerGroup::new(plan, env.ctx.clone()),
                TestFactory {
                    events: Arc::new(Mutex::new(Vec::new())),
                    crypto_polls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                    fail_io: false,
                    fail_crypto: false,
                    stop_on_poll: false,
                    start_delay: Duration::ZERO,
                    cpu,
                },
            )
        }

        #[test]
        fn prepare_rejects_known_numa_mismatch() {
            let env = racer_io::Env::host();
            let (mut group, _) = fixture(&env, 3);
            group.plan.pairs[0].io.numa_node = Some(0);
            group.plan.pairs[0].crypto.numa_node = Some(1);
            assert_eq!(group.prepare(false), Err(Error::InvalidConfiguration));
            assert_eq!(group.generation, 0);
        }

        #[test]
        fn prepare_rejects_contradictory_shared_crypto_metadata() {
            let env = racer_io::Env::host();
            for dimension in 0..3 {
                let (mut group, _) = fixture(&env, 4);
                let mut second = group.plan.pairs[0].clone();
                second.worker = WorkerId(1);
                match dimension {
                    0 => second.crypto.package += 1,
                    1 => second.crypto.core += 1,
                    _ => second.crypto.numa_node = Some(1),
                }
                group.plan.pairs.push(second);
                assert_eq!(group.prepare(false), Err(Error::InvalidConfiguration));
                assert_eq!(group.generation, 0);
            }
        }

        #[test]
        fn prepare_accepts_colocated_io_and_unknown_numa() {
            let env = racer_io::Env::host();
            for (io, crypto) in [
                (None, None),
                (Some(0), None),
                (None, Some(0)),
                (Some(0), Some(0)),
            ] {
                let (mut group, _) = fixture(&env, 4);
                group.plan.pairs[0].io.numa_node = io;
                group.plan.pairs[0].crypto.numa_node = crypto;
                let mut second = group.plan.pairs[0].clone();
                second.worker = WorkerId(1);
                group.plan.pairs.push(second);
                group.prepare(false).unwrap();
                assert_eq!(
                    runtime_plan(&group.plan).lanes.len() + runtime_plan(&group.plan).helpers.len(),
                    3
                );
            }
        }

        #[test]
        fn owned_start_drains_and_joins_both_pinned_local_services() {
            let env = racer_io::Env::host();
            let (mut group, factory) = fixture(&env, 3);
            let events = factory.events.clone();
            let scope = lifecycle_scope(&env.ctx.clock).unwrap();
            group.start_recipe(Arc::new(factory), &scope).unwrap();
            group.drain(&scope).unwrap();
            group.shutdown(&scope).unwrap();
            group.join().unwrap();
            let events = events.lock().unwrap();
            let position = |event| events.iter().position(|found| *found == event).unwrap();
            assert!(position("crypto-start") < position("io-build"));
            assert!(position("io-stop") < position("io-drain"));
            assert!(position("io-drain") < position("crypto-drain"));
            assert!(position("crypto-drain") < position("crypto-shutdown"));
            assert!(events.contains(&"io-shutdown"));
            assert_eq!(group.runtime.stats().done, 2);
            // Completed workers cannot retain cancellation slots in the caller's scope.
            assert_eq!(scope.cancellation.waiters(), 0);
        }

        #[test]
        fn startup_failure_rolls_back_and_owned_start_counts_caller() {
            let env = racer_io::Env::host();
            let scope = lifecycle_scope(&env.ctx.clock).unwrap();
            let (mut group, factory) = fixture(&env, 2);
            assert_eq!(
                group.start_recipe(Arc::new(factory), &scope),
                Err(Error::InvalidConfiguration)
            );
            for fail_crypto in [false, true] {
                let (mut group, mut factory) = fixture(&env, 3);
                factory.fail_crypto = fail_crypto;
                factory.fail_io = !fail_crypto;
                let expected = if fail_crypto {
                    Error::Unauthorized
                } else {
                    Error::InvalidRequest
                };
                assert_eq!(group.start_recipe(Arc::new(factory), &scope), Err(expected));
                assert_eq!(group.runtime.stats().coordinators, 0);
                assert_eq!(group.runtime.stats().done, 2);
            }
        }

        #[test]
        fn borrowed_run_uses_caller_and_restores_affinity_on_failure() {
            let env = racer_io::Env::host();
            let (group, mut factory) = fixture(&env, 2);
            // Reconstruct to infer the borrowed factory lifetime instead of 'static.
            let plan = AffinityPlan {
                pairs: group.plan.pairs.clone(),
                max_threads: 2,
                owner_cpu: None,
            };
            factory.stop_on_poll = true;
            let before = current_cpus().unwrap();
            let mut group = WorkerGroup::new(plan, env.ctx.clone());
            // A requested stop is a clean exit with a recorded reason.
            assert_eq!(group.run_recipe(&factory), Ok(()));
            assert_eq!(
                group.stop_reason(),
                Some(crate::lifecycle::StopReason::Requested)
            );
            assert_eq!(current_cpus().unwrap(), before);
            assert_eq!(group.runtime.stats().done, 2);
            assert!(factory.events.lock().unwrap().contains(&"crypto-shutdown"));
        }

        #[test]
        fn startup_budget_outlives_lifecycle_and_still_bounds_startup() {
            let env = racer_io::Env::host();
            assert!(crate::worker::LIFECYCLE_TIMEOUT == Duration::from_secs(30));
            for (budget, expected) in [
                (Duration::from_millis(50), Err(Error::DeadlineExceeded)),
                (Duration::from_secs(3600), Ok(())),
            ] {
                let (group, mut factory) = fixture(&env, 2);
                let plan = AffinityPlan {
                    pairs: group.plan.pairs.clone(),
                    max_threads: 2,
                    owner_cpu: None,
                };
                factory.stop_on_poll = true;
                factory.start_delay = Duration::from_millis(300);
                let mut group = WorkerGroup::new(plan, env.ctx.clone());
                let scope = startup_scope(budget, &env.ctx.clock).unwrap();
                let result = group.run_inner(&factory, &scope, false);
                // A long budget reaches steady state (which this fixture stops);
                // a short one fails startup. Both fully join every service.
                assert_eq!(result, expected);
                assert_eq!(group.runtime.stats().done, 2);
                assert!(factory.events.lock().unwrap().contains(&"crypto-shutdown"));
            }
        }

        #[test]
        fn borrowed_run_scope_stops_and_joins_on_deadline() {
            let env = racer_io::Env::host();
            let (group, factory) = fixture(&env, 2);
            let mut scoped = WorkerGroup::new(
                AffinityPlan {
                    pairs: group.plan.pairs.clone(),
                    max_threads: 2,
                    owner_cpu: None,
                },
                env.ctx.clone(),
            );
            let mut scope = lifecycle_scope(&env.ctx.clock).unwrap();
            scope.deadline =
                racer_io::deadline::Deadline(Instant::now() + Duration::from_millis(50));
            assert_eq!(
                scoped.run_recipe_with_scope(&factory, &scope),
                Err(Error::DeadlineExceeded)
            );
            assert_eq!(scoped.runtime.stats().done, 2);
        }

        #[test]
        fn engine_driver_wake_survives_noop_operation_poll() {
            use crate::test_support::WakeCounter;
            let env = racer_io::Env::host();
            let (_, factory) = fixture(&env, 3);
            let (io, port) = security::pair(WorkerId(0), 1, NonZeroUsize::new(1).unwrap());
            let mut engine = TestCrypto {
                factory,
                _port: Some(port),
            };
            let count = Arc::new(WakeCounter::default());
            engine.register_driver(&Waker::from(count.clone()));
            assert!(
                engine
                    ._port
                    .as_mut()
                    .expect("standalone crypto endpoint")
                    .poll_job(&mut Context::from_waker(futures::task::noop_waker_ref()))
                    .is_pending()
            );
            io.close_submissions().unwrap();
            assert_eq!(count.count(), 1);
        }

        #[test]
        fn pending_start_backend_failure_notifies_group_before_deadline() {
            use std::sync::atomic::AtomicBool;
            use std::sync::atomic::AtomicUsize;
            use std::sync::atomic::Ordering;
            let env = racer_io::Env::host();
            struct BackendFactory {
                resources: Resources,
                sibling_started: Arc<AtomicBool>,
                sibling_drained: Arc<AtomicBool>,
                fences: Arc<AtomicUsize>,
                wake: Arc<std::sync::Mutex<Option<Waker>>>,
            }
            struct BackendService {
                sibling_started: Arc<AtomicBool>,
                lane: usize,
                reporter: Option<FailureReporter<Error>>,
                sibling_drained: Arc<AtomicBool>,
                fences: Arc<AtomicUsize>,
                wake: Arc<std::sync::Mutex<Option<Waker>>>,
            }
            impl Factory<RequestScope> for BackendFactory {
                fn build_lane(&self, lane: usize) -> Result<Box<dyn Service<RequestScope>>> {
                    self.resources.build_lane(lane, |_, _| {
                        Ok(Box::new(BackendService {
                            sibling_started: self.sibling_started.clone(),
                            lane,
                            reporter: None,
                            sibling_drained: self.sibling_drained.clone(),
                            fences: self.fences.clone(),
                            wake: self.wake.clone(),
                        }))
                    })
                }
                fn build_helper(&self, lane: usize) -> Result<Box<dyn Service<RequestScope>>> {
                    self.resources.build_helper(lane, |_, runtime| {
                        Ok(Box::new(crate::security::PageCryptoEngine::new(runtime)))
                    })
                }
            }
            impl Service<RequestScope> for BackendService {
                fn set_failure_reporter(&mut self, reporter: FailureReporter<Error>) {
                    self.reporter = Some(reporter);
                }
                fn start<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
                    if self.lane != 0 {
                        self.sibling_started.store(true, Ordering::SeqCst);
                        if let Some(waker) = self.wake.lock().unwrap().take() {
                            waker.wake();
                        }
                        return Box::pin(async { Ok(()) });
                    }
                    let poll_ready = self.sibling_started.clone();
                    let wake = self.wake.clone();
                    // Exercise the exact resource-driver wrapper with a permanently
                    // pending application future; the backend fails once the sibling
                    // starts, and the sibling's start is this lane's wake source.
                    drive_local_with(
                        Box::pin(std::future::pending()),
                        self.reporter.as_ref(),
                        move |waker| {
                            *wake.lock().unwrap() = Some(waker.clone());
                            if poll_ready.load(Ordering::SeqCst) {
                                Err(Error::Io)
                            } else {
                                Ok(())
                            }
                        },
                    )
                }
                fn poll_budgeted(&mut self, _: &mut Context<'_>, _: usize) -> Result<()> {
                    Ok(())
                }
                fn drain<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
                    Box::pin(std::future::poll_fn(move |_| {
                        if self.lane == 1 {
                            self.sibling_drained.store(true, Ordering::SeqCst);
                        }
                        if self.sibling_drained.load(Ordering::SeqCst) {
                            Poll::Ready(Ok(()))
                        } else {
                            Poll::Pending
                        }
                    }))
                }
                fn fence<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
                    Box::pin(async move {
                        assert!(self.sibling_drained.load(Ordering::SeqCst));
                        self.fences.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    })
                }
                fn shutdown<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
                    Box::pin(async { Ok(()) })
                }
            }
            {
                let cpu = *current_cpus().unwrap().first().unwrap();
                let factory = Arc::new(BackendFactory {
                    resources: Resources::new(
                        crate::test_support::cluster::config(false).limits,
                        vec![WorkerId(0), WorkerId(1)],
                        1,
                        env.ctx.clone(),
                    )
                    .unwrap(),
                    sibling_started: Arc::default(),
                    sibling_drained: Arc::default(),
                    fences: Arc::default(),
                    wake: Arc::default(),
                });
                let mut group = Group::new(Plan {
                    lanes: (0..2)
                        .map(|i| Lane {
                            name: format!("failure-lane-{i}"),
                            cpu,
                        })
                        .collect(),
                    helpers: vec![Helper {
                        name: "failure-helper".into(),
                        cpu,
                        lanes: vec![0, 1],
                    }],
                    max_threads: 4,
                });
                let scope =
                    RequestScope::host(RequestId([0; 16]), Instant::now() + Duration::from_secs(3))
                        .unwrap();
                let started = Instant::now();
                assert_eq!(group.start(factory.clone(), &scope), Err(Error::Io));
                assert!(
                    started.elapsed() < Duration::from_secs(1),
                    "backend failure must not wait for the startup deadline"
                );
                assert_eq!(group.stats().done, 3);
                assert_eq!(factory.fences.load(Ordering::SeqCst), 4);
            }
        }

        #[test]
        fn pending_drain_backend_failure_notifies_without_releasing_ownership() {
            use std::sync::atomic::AtomicBool;
            use std::sync::atomic::AtomicUsize;
            use std::sync::atomic::Ordering;
            let env = racer_io::Env::host();
            struct PendingFactory {
                resources: Resources,
                release: Arc<AtomicBool>,
                fences: Arc<AtomicUsize>,
                closes: Arc<AtomicUsize>,
                drivers: Arc<AtomicUsize>,
                drops: Arc<AtomicUsize>,
                pending_fence: bool,
                wake: Arc<std::sync::Mutex<Option<Waker>>>,
            }
            struct PendingDrain {
                owner: thread::ThreadId,
                release: Arc<AtomicBool>,
                fences: Arc<AtomicUsize>,
                reporter: Option<FailureReporter<Error>>,
                closes: Arc<AtomicUsize>,
                drivers: Arc<AtomicUsize>,
                drops: Arc<AtomicUsize>,
                pending_fence: bool,
                wake: Arc<std::sync::Mutex<Option<Waker>>>,
            }
            impl Factory<RequestScope> for PendingFactory {
                fn build_lane(&self, lane: usize) -> Result<Box<dyn Service<RequestScope>>> {
                    self.resources.build_lane(lane, |_, _| {
                        Ok(Box::new(PendingDrain {
                            owner: thread::current().id(),
                            release: self.release.clone(),
                            fences: self.fences.clone(),
                            reporter: None,
                            closes: self.closes.clone(),
                            drivers: self.drivers.clone(),
                            drops: self.drops.clone(),
                            pending_fence: self.pending_fence,
                            wake: self.wake.clone(),
                        }))
                    })
                }
                fn build_helper(&self, lane: usize) -> Result<Box<dyn Service<RequestScope>>> {
                    self.resources.build_helper(lane, |_, runtime| {
                        Ok(Box::new(crate::security::PageCryptoEngine::new(runtime)))
                    })
                }
            }
            impl Drop for PendingDrain {
                fn drop(&mut self) {
                    assert_eq!(thread::current().id(), self.owner);
                    assert!(self.release.load(Ordering::SeqCst));
                    self.drops.fetch_add(1, Ordering::SeqCst);
                }
            }
            impl Service<RequestScope> for PendingDrain {
                fn set_failure_reporter(&mut self, reporter: FailureReporter<Error>) {
                    self.reporter = Some(reporter);
                }
                fn start<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
                    Box::pin(async { Ok(()) })
                }
                fn register_driver(&self, _: &Waker) {
                    self.drivers.fetch_add(1, Ordering::SeqCst);
                }
                fn poll_budgeted(&mut self, _: &mut Context<'_>, _: usize) -> Result<()> {
                    Ok(())
                }
                fn drain<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
                    if self.pending_fence {
                        return Box::pin(async { Ok(()) });
                    }
                    let release = self.release.clone();
                    let wake = self.wake.clone();
                    drive_local_with(
                        Box::pin(std::future::poll_fn(move |cx| {
                            *wake.lock().unwrap() = Some(cx.waker().clone());
                            if release.load(Ordering::SeqCst) {
                                Poll::Ready(Ok(()))
                            } else {
                                Poll::Pending
                            }
                        })),
                        self.reporter.as_ref(),
                        |_| Err(Error::Io),
                    )
                }
                fn fence<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
                    if self.pending_fence {
                        let release = self.release.clone();
                        let fences = self.fences.clone();
                        let reporter = self.reporter.clone();
                        let wake = self.wake.clone();
                        return Box::pin(std::future::poll_fn(move |cx| {
                            *wake.lock().unwrap() = Some(cx.waker().clone());
                            if release.load(Ordering::SeqCst) {
                                fences.fetch_add(1, Ordering::SeqCst);
                                Poll::Ready(Ok(()))
                            } else {
                                reporter
                                    .as_ref()
                                    .expect("forwarded reporter")
                                    .report(Error::Io);
                                Poll::Pending
                            }
                        }));
                    }
                    Box::pin(async move {
                        assert!(self.release.load(Ordering::SeqCst));
                        self.fences.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    })
                }
                fn close(&mut self) -> Result<()> {
                    self.closes.fetch_add(1, Ordering::SeqCst);
                    // The outer crypto queue must still close on an inner error.
                    if self.pending_fence {
                        Ok(())
                    } else {
                        Err(Error::Io)
                    }
                }
                fn shutdown<'a>(&'a mut self, _: &'a RequestScope) -> Operation<'a, ()> {
                    Box::pin(async { Ok(()) })
                }
            }
            for pending_fence in [false, true] {
                let cpu = *current_cpus().unwrap().first().unwrap();
                let factory = Arc::new(PendingFactory {
                    resources: Resources::new(
                        crate::test_support::cluster::config(false).limits,
                        vec![WorkerId(0)],
                        1,
                        env.ctx.clone(),
                    )
                    .unwrap(),
                    release: Arc::default(),
                    fences: Arc::default(),
                    closes: Arc::default(),
                    drivers: Arc::default(),
                    drops: Arc::default(),
                    pending_fence,
                    wake: Arc::default(),
                });
                let mut group = Group::new(Plan {
                    lanes: vec![Lane {
                        name: "pending-drain".into(),
                        cpu,
                    }],
                    helpers: vec![Helper {
                        name: "pending-helper".into(),
                        cpu,
                        lanes: vec![0],
                    }],
                    max_threads: 3,
                });
                let scope =
                    RequestScope::host(RequestId([0; 16]), Instant::now() + Duration::from_secs(3))
                        .unwrap();
                group.start(factory.clone(), &scope).unwrap();
                // Startup completion can precede the first serving-loop turn.
                // Observe driver registration before requesting drain rather
                // than racing that transition from another thread.
                while factory.drivers.load(Ordering::SeqCst) == 0 {
                    assert!(Instant::now() < scope.deadline.0, "driver startup watchdog");
                    thread::yield_now();
                }
                let started = Instant::now();
                let result = group.drain(&scope);
                let elapsed = started.elapsed();
                let before = group.stats();
                let fences_before = factory.fences.load(Ordering::SeqCst);
                let drops_before = factory.drops.load(Ordering::SeqCst);
                // Release before assertions so a failed regression cannot hang Drop.
                factory.release.store(true, Ordering::SeqCst);
                if let Some(waker) = factory.wake.lock().unwrap().take() {
                    waker.wake();
                }
                let joined = group.join();
                assert_eq!(result, Err(Error::Io));
                assert!(elapsed < Duration::from_secs(1));
                assert_eq!(before.drained, 0);
                assert!(before.done < 2);
                assert_eq!(fences_before, 0);
                assert_eq!(drops_before, 0);
                assert_eq!(joined, Err(Error::Io));
                assert_eq!(factory.fences.load(Ordering::SeqCst), 2);
                assert_eq!(group.stats().done, 2);
                assert_eq!(factory.drops.load(Ordering::SeqCst), 1);
                assert!(factory.closes.load(Ordering::SeqCst) > 0);
                assert!(factory.drivers.load(Ordering::SeqCst) > 0);
            }
        }

        #[test]
        fn later_pair_allocation_failure_stops_and_joins_started_pair() {
            let env = racer_io::Env::host();
            let (mut group, factory) = fixture(&env, 5);
            let events = factory.events.clone();
            let mut second = group.plan.pairs[0].clone();
            second.worker = WorkerId(1);
            group.plan.pairs.push(second);
            let scope = lifecycle_scope(&env.ctx.clock).unwrap();
            let result = group.start_with_allocator(
                Arc::new(factory),
                &scope,
                |worker, generation, capacity| {
                    if worker == WorkerId(0) {
                        return security::try_pair(worker, generation, capacity);
                    }
                    // All endpoints are allocated before any owning thread starts.
                    Err(Error::Overloaded)
                },
            );
            assert_eq!(result, Err(Error::Overloaded));
            assert_eq!(group.runtime.stats().coordinators, 0);
            assert_eq!(group.runtime.stats().done, 0);
            let events = events.lock().unwrap();
            assert!(events.is_empty());
        }

        #[test]
        fn scoped_allocation_failure_joins_started_crypto_and_restores_affinity() {
            let env = racer_io::Env::host();
            let (group, factory) = fixture(&env, 4);
            let mut plan = AffinityPlan {
                pairs: group.plan.pairs.clone(),
                max_threads: 4,
                owner_cpu: None,
            };
            let mut second = plan.pairs[0].clone();
            second.worker = WorkerId(1);
            plan.pairs.push(second);
            let mut scoped = WorkerGroup::new(plan, env.ctx.clone());
            let scope = lifecycle_scope(&env.ctx.clock).unwrap();
            let before = current_cpus().unwrap();
            let result = scoped.run_with_allocator(
                &factory,
                &scope,
                false,
                |worker, generation, capacity| {
                    if worker == WorkerId(0) {
                        return security::try_pair(worker, generation, capacity);
                    }
                    Err(Error::Overloaded)
                },
            );
            assert_eq!(result, Err(Error::Overloaded));
            assert_eq!(current_cpus().unwrap(), before);
            assert_eq!(scoped.runtime.stats().done, 0);
            assert_eq!(scoped.runtime.stats().coordinators, 0);
            let events = factory.events.lock().unwrap();
            assert!(events.is_empty());
        }
    }
}
