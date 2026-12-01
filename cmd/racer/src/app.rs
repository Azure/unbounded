//! Dependency composition and ordered node/worker lifecycle.
//!
//! Startup validates budgets/cpuset/geometry, enrolls credentials, opens O_DIRECT
//! slabs, recovers checkpoints, accepts a compatible snapshot, then starts workers
//! and listeners. Readiness follows usable resources. Control publication is a sole
//! node-level owner distributing immutable snapshots/key epochs to worker handles.
//!
//! Shutdown stops admission, drains reads/relays and dirty writes to the deadline,
//! optionally checkpoints a consistent all-worker cut, revokes RDMA permissions,
//! fences kernel/NIC references, then destroys buffers/devices and owned sockets.
//! Cache removal closes new admission; accepted resource owners drain independently.
//! Startup failures roll back created resources. Constructors perform no operational I/O.

use crate::admission::AdmissionPolicy;
use crate::client::RequestParser;
use crate::client::Responses;
use crate::client::listener::ClientListeners;
use crate::client::listener::PreparedListeners;
use crate::config::Config;
use crate::config::Limits;
use crate::control::CacheTransition;
use crate::control::ControlEndpoint;
use crate::control::ReactorControlIo;
use crate::control::Snapshot;
use crate::control::cell::PublicationCell;
use crate::control::publication::PublicationTarget;
use crate::control::rails::RailJournal;
use crate::control::session::Session;
use crate::control::transient;
use crate::enrollment::Enrollment;
use crate::error::Error;
use crate::error::Operation;
use crate::error::Result;
use crate::http::Delivery;
use crate::http::HttpPool;
use crate::memory::BufferPool;
use crate::memory::MemoryCache;
use crate::model::RequestId;
use crate::model::WorkerId;
use crate::origin::Origin;
use crate::origin::OriginClient;
use crate::peer::Relay;
use crate::peer::Requester;
use crate::peer::forwarding::Forwarding;
use crate::peer::protocol::Signatures;
use crate::peer::server::PeerServer;
use crate::peer::transport::Transfers;
use crate::rdma::Links;
use crate::read::Coordinator;
use crate::read::candidates::CandidatePolicy;
use crate::read::dispatch::NodeDirectory;
use crate::read::dispatch::WorkerDirectory;
use crate::read::dispatch::WorkerEndpoint;
use crate::read::dispatch::WorkerMap;
use crate::read::fill::Fill;
use crate::read::fill::FillDependencies;
use crate::read::flight::Flights;
use crate::read::metadata::MetadataDependencies;
use crate::read::metadata::MetadataService;
use crate::read::range_stream::RangeStreams;
use crate::runtime::HashMap;
use crate::runtime::Reactor;
use crate::runtime::RequestScope;
use crate::security::CredentialCrypto;
use crate::security::PageCrypto;
use crate::security::PageCryptoEngine;
use crate::store::Store;
use crate::store::StoreReader;
use crate::store::StoreWriter;
use crate::store::catalog::Index;
use crate::store::catalog::SegmentClock;
use crate::store::checkpoint::CheckpointGeometry;
use crate::store::checkpoint::Checkpointer;
use crate::store::checkpoint::Recovery;
use crate::store::checkpoint::ShardImage;
use crate::telemetry::Gauge;
use crate::telemetry::Health;
use crate::telemetry::Resources;
#[cfg(test)]
use crate::telemetry::State;
use crate::telemetry::Telemetry;
use crate::topology::LinkHealth;
use crate::topology::Paths;
use crate::topology::Placement;
use crate::worker::AffinityPlan;
use crate::worker::CryptoRuntime;
use crate::worker::WorkerGroup;
use crate::worker::WorkerRuntime;
use racer_crypto::identity::BundleInstaller;
use racer_crypto::identity::Certificates;
use racer_crypto::identity::KeyEpochs;
use racer_crypto::identity::KeyPurpose;
use racer_crypto::identity::Keyring;
use racer_wire::control::CacheDefinition;
use racer_wire::control::NodeId;
use std::cell::RefCell;
use std::num::NonZeroUsize;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::Ordering;
use std::sync::atomic::{AtomicU64, AtomicUsize};
use std::task::Context;
use std::task::Poll;
use std::time::Duration;
use std::time::UNIX_EPOCH;

use crate::drivers::poll_task;

mod devices;
/// Whole-application deterministic simulation harness: real worker graphs on
/// `Driver::Sim`, driven by `racer-dst` (test support only, not a public API).
#[cfg(any(test, feature = "dst"))]
#[doc(hidden)]
pub mod dst;
mod file_storage;
mod native;
mod recovery;
pub(crate) mod rollout;

use recovery::CheckpointCut;

/// Node-level composition and startup owner for the worker service group.
pub struct Application {
    resources: std::sync::OnceLock<crate::worker::Resources>,

    config: Arc<Config>,

    node: Arc<NodeState>,

    limits: Limits,

    discovered_nics: Vec<racer_wire::control::RailMapping>,

    /// Worker context every lane, helper, and lifecycle scope runs on.
    ctx: racer_io::WorkerCtx,
}

/// Shared immutable-publication and partitioned-admission roots. No Rc worker
/// graph crosses a thread. Worker zero alone drives enrollment/control reloads.
pub struct NodeState {
    devices: Option<devices::Plan>,
    /// The process-wide GPU helper slot. In `RACER_ENABLE_GPU=auto` it
    /// starts on the first `gpu-read`; read it with `get()`, which never
    /// starts it.
    gpu: Arc<crate::gpu_slot::GpuSlot>,
    inventory: Arc<crate::rdma::Inventory>,

    /// Startup-fixed selector and claimed disks for `/debug/hardware`.
    /// Shared via `Arc` so each request clones a pointer, not the disk list;
    /// the report's own copy is still charged against the walk budget.
    hardware: Arc<crate::hardware::Context>,

    /// Startup-fixed effective sizing as JSON for `/debug/config`; empty until sized.
    sizing: Arc<str>,

    send_tag: crate::telemetry::Samples,

    profiling: std::sync::OnceLock<Arc<crate::profiling::ProfilingController>>,

    hedges: std::sync::OnceLock<Arc<crate::read::candidates::Hedges>>,

    peer_admission: Arc<crate::peer::AdaptivePeers>,

    subscriptions: Arc<crate::peer::subscriptions::Subscriptions>,

    ingress: Arc<crate::admission::Ingress>,

    /// Inbound peer sockets, admitted against `PeerIngressConnection`.
    peer_ingress: Arc<crate::admission::Ingress>,

    metrics: Vec<(WorkerId, crate::telemetry::Metrics)>,

    failures: crate::telemetry::Failures,

    publications: Arc<PublicationCell<Snapshot>>,

    keys: Arc<KeyEpochs>,

    control_worker: WorkerId,

    workers: Arc<NodeDirectory>,

    count: usize,

    prepared: AtomicUsize,

    /// Usable disk cache bytes, summed by workers as they prepare storage.
    disk_capacity: AtomicU64,

    checkpoint: Mutex<CheckpointCut>,

    periodic_checkpoint: Mutex<CheckpointCut>,

    recovery: Mutex<recovery::RecoveryCut>,

    observations: Observations,

    native: native::NativeNode,

    cache_rollout: crate::app::rollout::Rollout<WorkerId, Vec<CacheDefinition>>,

    /// Process-wide memory-pressure level, written only by the control worker.
    pressure: crate::pressure::SharedPressure,

    /// Native Azure origin limits, token caches, and TLS trust roots.
    azure: crate::origin::azure::AzureNode,

    /// Node-wide monotonic and wall time.
    clock: racer_io::Clock,
}

impl Default for NodeState {
    fn default() -> Self {
        // Production replaces the default node before running workers.
        let ctx = racer_io::WorkerCtx::host();
        Self::new(vec![WorkerId(0), WorkerId(1)], 16, ctx).expect("valid default worker map")
    }
}

impl NodeState {
    /// The default two-worker node on a test role's time and entropy.
    #[cfg(test)]
    pub(crate) fn on(ctx: racer_io::WorkerCtx) -> Self {
        Self::new(vec![WorkerId(0), WorkerId(1)], 16, ctx).expect("valid default worker map")
    }

    /// Allocate shared state with default peer admission for the registered workers.
    fn new(workers: Vec<WorkerId>, capacity: usize, ctx: racer_io::WorkerCtx) -> Result<Self> {
        Self::with_peer_admission(workers, capacity, Default::default(), ctx)
    }

    /// Allocate node-wide authorities and partitioned metrics for the worker set.
    fn with_peer_admission(
        workers: Vec<WorkerId>,
        capacity: usize,
        peer_config: crate::peer::Config,
        ctx: racer_io::WorkerCtx,
    ) -> Result<Self> {
        let clock = ctx.clock.clone();
        let count = workers.len();
        let map = Arc::new(WorkerMap::new(workers.clone())?);
        let metrics = crate::telemetry::Metrics::for_workers(count)?;
        let peer_admission =
            crate::peer::AdaptivePeers::new(peer_config, metrics[0].clone(), clock.clone())?;
        Ok(Self {
            peer_admission,
            devices: None,
            gpu: Default::default(),
            inventory: Arc::new(crate::rdma::Inventory::default()),
            hardware: Default::default(),
            sizing: Arc::from(""),
            send_tag: Default::default(),
            profiling: Default::default(),
            hedges: std::sync::OnceLock::new(),
            ingress: Arc::new(crate::admission::Ingress::new(&workers)),
            peer_ingress: Arc::new(crate::admission::Ingress::for_peers(&workers)),
            subscriptions: Arc::new(crate::peer::subscriptions::Subscriptions::new(
                Default::default(),
            )?),
            publications: Arc::new(PublicationCell::new(Snapshot::retention(2))),
            metrics: workers.iter().copied().zip(metrics).collect(),
            failures: crate::telemetry::Failures::with_clock(clock.clone()),
            keys: Arc::new(KeyEpochs::with_clock(crate::enrollment::wall_clock(&clock))),
            control_worker: WorkerId(0),
            cache_rollout: crate::app::rollout::Rollout::new(workers.iter().copied()),
            workers: Arc::new(NodeDirectory::new(map, workers, capacity, ctx)?),
            count,
            prepared: AtomicUsize::new(0),
            disk_capacity: AtomicU64::new(0),
            checkpoint: Mutex::new(CheckpointCut::default()),
            periodic_checkpoint: Mutex::new(CheckpointCut::default()),
            recovery: Mutex::new(recovery::RecoveryCut::default()),
            observations: Observations::default(),
            native: native::NativeNode::default(),
            clock: clock.clone(),
            azure: crate::origin::azure::AzureNode::unconfigured(),
            pressure: Default::default(),
        })
    }
}

/// Remove slab files left by workers that no longer exist after a worker-count change.
///
/// Only regular files named `worker-<id>-slab-0.dat` with an id outside `workers` are
/// removed. Each file is removed only while holding the same exclusive lock that slab
/// startup takes, and only if the path still names the locked inode, so a concurrent
/// instance's live slabs are skipped. Failures are logged and ignored because stale
/// files never affect correctness.
fn prune_stale_slab_files(directory: &std::path::Path, workers: &[WorkerId]) {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;

    // Like slab startup, never follow a symlink in any path component, so a
    // directory that slab startup would reject is never enumerated or modified.
    let Some(dir) = open_slab_directory_nofollow(directory) else {
        return;
    };
    // SAFETY: dup borrows a live descriptor; fdopendir takes ownership on success.
    let stream = unsafe {
        let fd = libc::fcntl(dir.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0);
        if fd < 0 {
            return;
        }
        let stream = libc::fdopendir(fd);
        if stream.is_null() {
            libc::close(fd);
            return;
        }
        stream
    };
    let mut names = Vec::new();
    loop {
        // SAFETY: stream is a live DIR* owned by this function.
        let entry = unsafe { libc::readdir(stream) };
        if entry.is_null() {
            break;
        }
        // SAFETY: readdir returned a valid entry with a NUL-terminated name.
        names.push(unsafe { std::ffi::CStr::from_ptr((*entry).d_name.as_ptr()) }.to_owned());
    }
    // SAFETY: stream is live and closed exactly once.
    unsafe { libc::closedir(stream) };

    for name in names {
        let Some(id) = name
            .to_str()
            .ok()
            .and_then(|n| n.strip_prefix("worker-"))
            .and_then(|n| n.strip_suffix("-slab-0.dat"))
            .and_then(|n| n.parse::<u16>().ok())
        else {
            continue;
        };
        if workers.contains(&WorkerId(id)) {
            continue;
        }
        let path = directory.join(std::ffi::OsStr::from_bytes(name.to_bytes()));
        // O_NONBLOCK keeps a FIFO from hanging; the fstat below rejects non-files.
        // SAFETY: live directory FD and NUL-terminated name.
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            )
        };
        if fd < 0 {
            eprintln!(
                "racer: stage=slabs failed to open stale slab file {}: {}",
                path.display(),
                std::io::Error::last_os_error()
            );
            continue;
        }
        // SAFETY: successful openat returned a uniquely owned descriptor.
        let file = unsafe { std::fs::File::from_raw_fd(fd) };
        let Ok(locked) = file.metadata() else {
            continue;
        };
        if !locked.is_file() {
            continue;
        }
        // SAFETY: flock synchronously borrows this live descriptor.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            eprintln!(
                "racer: stage=slabs kept locked stale slab file {}: {}",
                path.display(),
                std::io::Error::last_os_error()
            );
            continue;
        }
        // SAFETY: zeroed stat is a valid out-parameter; FD and name are live.
        let mut current: libc::stat = unsafe { std::mem::zeroed() };
        let same = unsafe {
            libc::fstatat(
                dir.as_raw_fd(),
                name.as_ptr(),
                &mut current,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } == 0
            && current.st_mode & libc::S_IFMT == libc::S_IFREG
            && current.st_dev == locked.dev()
            && current.st_ino == locked.ino();
        if !same {
            continue;
        }
        // The lock is held until `file` drops, after the unlink.
        // SAFETY: live directory FD and NUL-terminated name.
        if unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) } == 0 {
            eprintln!(
                "racer: stage=slabs removed stale slab file {}",
                path.display()
            );
        } else {
            eprintln!(
                "racer: stage=slabs failed to remove stale slab file {}: {}",
                path.display(),
                std::io::Error::last_os_error()
            );
        }
    }
}

/// Open `directory` for reading by resolving each component relative to its
/// already-open predecessor with `O_NOFOLLOW`, matching the slab startup path
/// walk in `alloc/src/slab.rs` (`open_private_file`). Returns `None` when any
/// component is a symlink, missing, or `..`, or the path is not a directory.
fn open_slab_directory_nofollow(directory: &std::path::Path) -> Option<std::fs::File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Component;

    if directory
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return None;
    }
    let anchor = if directory.is_absolute() { c"/" } else { c"." };
    // SAFETY: valid C path; no borrowed memory retained by open.
    let fd = unsafe {
        libc::open(
            anchor.as_ptr(),
            libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return None;
    }
    // SAFETY: open returned a new, uniquely owned descriptor.
    let mut current = unsafe { std::fs::File::from_raw_fd(fd) };
    for component in directory.components() {
        let Component::Normal(component) = component else {
            continue;
        };
        let name = std::ffi::CString::new(component.as_bytes()).ok()?;
        let flags = libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW;
        // SAFETY: live directory FD and NUL-terminated component.
        let next = unsafe { libc::openat(current.as_raw_fd(), name.as_ptr(), flags) };
        if next < 0 {
            return None;
        }
        // SAFETY: successful openat returned a uniquely owned descriptor.
        current = unsafe { std::fs::File::from_raw_fd(next) };
    }
    // Reopen the verified O_PATH directory for reading. "." relative to the
    // O_PATH descriptor refers to that same inode and is not a symlink.
    // SAFETY: live O_PATH directory FD and static NUL-terminated name.
    let fd = unsafe {
        libc::openat(
            current.as_raw_fd(),
            c".".as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return None;
    }
    // SAFETY: successful openat returned a uniquely owned descriptor.
    Some(unsafe { std::fs::File::from_raw_fd(fd) })
}

impl Application {
    /// Composition only. Does not open files, spawn threads, or accept requests.
    pub fn assemble(config: Config) -> Result<Self> {
        Ok(Self {
            resources: std::sync::OnceLock::new(),
            limits: config.limits.clone(),
            config: Arc::new(config),
            node: Arc::new(NodeState::default()),
            discovered_nics: Vec::new(),
            ctx: racer_io::WorkerCtx::host(),
        })
    }

    /// Discover resources, enroll the node, and run its worker group until shutdown.
    pub fn run(mut self) -> Result<()> {
        self.discovered_nics = crate::rdma::inventory();
        let mut plan = AffinityPlan::discover(&self.config)?;
        log_worker_plan("planned", &plan);
        // Defaulted limits are stated per worker. Scale them to node-wide totals
        // before sizing partitions them back out, so lane budgets stay constant
        // as cores are added instead of shrinking until workers are shed. Then
        // fit the defaults to node memory and descriptors at the planned count;
        // shedding workers afterwards only needs fewer descriptors.
        let memory = crate::sizing::MemoryFacts::read();
        let nofile_hard = crate::fd_limit::hard_limit()?;
        let config = Arc::get_mut(&mut self.config).ok_or(Error::Internal)?;
        let unset = config.scaled_limits;
        config.scale_limits(plan.pairs.len())?;
        let floors = worker_floors(
            &config.limits,
            plan.pairs.len() as u64,
            config.pprof_enabled,
        );
        crate::sizing::fit(
            &mut config.limits,
            &unset,
            plan.pairs.len(),
            config.enable_rdma,
            &floors,
            crate::sizing::memory_cap(&memory),
            nofile_hard,
        )?;
        self.limits = size_workers_policy(
            &self.config.limits,
            &mut plan,
            self.config.enable_rdma,
            self.config.pprof_enabled,
            self.config.io_workers.is_some(),
        )?;
        self.config.admission_history_per_worker(plan.pairs.len())?;
        // Every admitted connection is a descriptor; check before any opens.
        crate::fd_limit::ensure(&self.config.limits, plan.pairs.len())?;
        log_worker_plan("final", &plan);
        let sizing = crate::sizing::Summary::new(
            &self.config.limits,
            plan.pairs.len(),
            plan.crypto_groups().len(),
            self.config.enable_rdma,
            &memory,
            nofile_hard,
        );
        eprintln!("{}", sizing.log_line());
        let mut node = NodeState::with_peer_admission(
            plan.pairs.iter().map(|p| p.worker).collect(),
            self.limits.queue_entries.get(),
            self.config.peer_admission,
            self.ctx.clone(),
        )?;
        node.sizing = Arc::from(sizing.json());
        node.azure = crate::origin::azure::AzureNode::new(&self.config.origin);
        self.node = Arc::new(node);
        self.node.workers.prefetch.configure(self.config.prefetch)?;
        Arc::get_mut(&mut self.node)
            .ok_or(Error::Internal)?
            .publications = Arc::new(PublicationCell::new(Snapshot::retention(
            self.config.limits.retained_snapshots.get(),
        )));
        self.node.inventory.update(self.discovered_nics.clone())?;
        let gpu = self.gpu_slot()?;
        self.node.metrics[0].1.gpu().attach_slot(gpu.clone());
        Arc::get_mut(&mut self.node).ok_or(Error::Internal)?.gpu = gpu;
        if self.config.enable_rdma {
            self.node.native.place(&plan)?;
            self.node
                .native
                .prepare(plan.pairs.iter().map(|p| p.worker), &self.limits)?;
        }
        // Shares handlers the entry point may already hold across cluster bootstrap;
        // a stop requested before this point stays pending.
        let signals = StopSignals::install()?;
        if self.config.managed() && self.config.managed_control.is_none() {
            // Managed mode has no static endpoint; startup must attach control first.
            return Err(Error::InvalidConfiguration);
        }
        let (identity, enrolled_selector) = if self.config.managed() {
            // Election and enrollment outlive any data request deadline; keep the
            // embedded control alive and retry bounded attempts until stopped.
            let enrolled = retry_enrollment(
                || {
                    let attempt = scope(&self.node.clock, MANAGED_ENROLLMENT_ATTEMPT)?;
                    bootstrap(
                        &self.config,
                        &self.node,
                        &self.limits,
                        &attempt,
                        &self.ctx,
                        Some(&plan),
                    )
                },
                stop_requested,
                MANAGED_ENROLLMENT_PACE,
            );
            match enrolled {
                Ok(enrolled) => enrolled,
                // A signal during enrollment is a clean stop, as it is once running.
                Err(error) if signal_stop(error, signals.requested()) => return Ok(()),
                Err(error) => return Err(error),
            }
        } else {
            let scope = scope(&self.node.clock, self.config.request_timeout)?;
            bootstrap(
                &self.config,
                &self.node,
                &self.limits,
                &scope,
                &self.ctx,
                Some(&plan),
            )?
        };
        let selector = self
            .config
            .managed_control
            .as_ref()
            .and_then(|managed| managed.block_devices.clone())
            .or(enrolled_selector);
        let devices = devices::discover(&self.config, selector.as_deref(), plan.pairs.len());
        let config = Arc::get_mut(&mut self.config).ok_or(Error::Internal)?;
        if let Some(devices) = &devices {
            config.segment_bytes = Some(devices::segment_bytes(config));
            config.checkpoint_bytes =
                Some(std::num::NonZeroUsize::new(devices.checkpoint_bytes).ok_or(Error::Internal)?);
        } else {
            let workers: Vec<_> = plan.pairs.iter().map(|p| p.worker).collect();
            // Prune first, so sizing sees only the slab files this run keeps.
            prune_stale_slab_files(&config.slab_directory, &workers);
            let sizes = file_storage::size(config, &workers)?;
            config.slab_bytes = Some(sizes.slab_bytes);
            config.segment_bytes = Some(sizes.segment_bytes);
            config.disk_page_entries =
                std::num::NonZeroUsize::new(sizes.page_entries.saturating_mul(workers.len()));
            config.checkpoint_bytes = std::num::NonZeroUsize::new(sizes.checkpoint_bytes);
        }
        let node = Arc::get_mut(&mut self.node).ok_or(Error::Internal)?;
        node.hardware = Arc::new(crate::hardware::Context {
            block_device_selector: selector.clone(),
            claimed_disks: devices
                .as_ref()
                .map(devices::Plan::claimed_disks)
                .unwrap_or_default(),
        });
        node.devices = devices;
        Arc::get_mut(&mut self.config)
            .ok_or(Error::InvalidConfiguration)?
            .node = identity;
        self.prepare_workers(Some(&plan))?;
        // The owner thread outlives the worker group: lanes and crypto jobs
        // return its page buffers while they drain, and dropping it after the
        // group joins waits for the owner to drain.
        // A spare CPU keeps grant latency off busy crypto helpers.
        let owner = match plan.owner_cpu() {
            Some(cpu) if self.config.enable_rdma => {
                self.node.native.start_owner(cpu, self.ctx.clone())?
            }
            _ => None,
        };
        let mut workers = WorkerGroup::new(plan, self.ctx.clone());
        // A stop signal is a clean stop, not an error; failures recorded
        // before or after it still fail the run.
        workers.observe_stop_signal();
        let result = if self.config.managed() {
            workers.run_with_startup(&self, None)
        } else {
            workers.run(&self)
        };
        drop(workers);
        let stopped = owner.map_or(Ok(()), native::OwnerThread::shutdown);
        drop(signals);
        result.and(stopped)
    }
}

/// Whether `error` is the cancellation a requested SIGTERM/SIGINT produces, so the
/// process stops cleanly instead of reporting a fatal failure.
fn signal_stop(error: Error, requested: bool) -> bool {
    requested && error == Error::Canceled
}

/// Budget for one managed enrollment attempt, independent of data request deadlines.
const MANAGED_ENROLLMENT_ATTEMPT: Duration = Duration::from_secs(60);

/// Bound for one startup control turn (enrollment attempt or publication poll).
const CONTROL_TURN: Duration = Duration::from_secs(racer_wire::control::POLL_WAIT.as_secs() + 30);

/// A fresh scope for one control turn, never outliving `startup`.
///
/// The turn owns its own cancellation so its expiry never cancels startup.
fn control_turn(startup: &RequestScope, limit: Duration) -> Result<RequestScope> {
    let mut turn = scope(startup.clock(), limit)?;
    if let Some(deadline) = startup.deadline_at()
        && deadline < turn.deadline.0
    {
        turn.deadline.0 = deadline;
    }
    Ok(turn)
}

/// Least time between managed enrollment attempts.
const MANAGED_ENROLLMENT_PACE: Duration = Duration::from_secs(1);

/// Repeat `attempt` while it fails transiently, pacing attempts and honoring `stop`.
///
/// Each attempt fully fences its own reactor before returning. Permanent errors
/// (identity, cluster binding, configuration) are returned without retry.
fn retry_enrollment<T>(
    mut attempt: impl FnMut() -> Result<T>,
    stop: impl Fn() -> bool,
    pace: Duration,
) -> Result<T> {
    let mut attempts = 0u64;
    loop {
        if stop() {
            return Err(Error::Canceled);
        }
        let started = std::time::Instant::now();
        match attempt() {
            Ok(value) => return Ok(value),
            Err(error) if crate::control::transient(error) && !stop() => {
                attempts += 1;
                eprintln!(
                    "racer: stage=enrollment state=retrying attempt={attempts} error={error}"
                );
            }
            Err(error) if stop() && crate::control::transient(error) => {
                return Err(Error::Canceled);
            }
            Err(error) => return Err(error),
        }
        // Sleep in short slices so a stop request is observed promptly.
        let resume = started + pace;
        while std::time::Instant::now() < resume {
            if stop() {
                return Err(Error::Canceled);
            }
            std::thread::sleep(
                resume
                    .saturating_duration_since(std::time::Instant::now())
                    .min(Duration::from_millis(50)),
            );
        }
    }
}

/// Create a bounded scope for application-owned lifecycle operations.
fn scope(clock: &racer_io::Clock, timeout: Duration) -> Result<RequestScope> {
    RequestScope::with_clock(RequestId([0; 16]), clock.now() + timeout, clock.clone())
}

fn untimed(clock: &racer_io::Clock) -> Result<RequestScope> {
    RequestScope::untimed(RequestId([0; 16]), clock.clone())
}

/// Retry enrollment under the original startup scope and the session's backoff.
async fn start_control(
    control: &Session,
    reactor: Rc<Reactor>,
    startup: &RequestScope,
) -> Result<crate::enrollment::LocalSigningIdentity> {
    loop {
        startup.check()?;
        let turn = control_turn(startup, CONTROL_TURN)?;
        match control.start(&turn).await {
            Ok(identity) => return Ok(identity),
            Err(error) if transient(error) => {
                startup.check()?;
                ReactorControlIo::new(reactor.clone())
                    .sleep(
                        control
                            .next_attempt()
                            .unwrap_or_else(|| reactor.ctx().now()),
                        startup,
                    )
                    .await?;
            }
            Err(error) => return Err(error),
        }
    }
}

/// Name the worker stage whose error is about to end the worker group. The
/// process exit message carries only the error, so without this line a fatal
/// failure cannot be attributed. Cancellation is the normal stop path.
fn stage_result<T>(worker: WorkerId, stage: &str, result: Result<T>) -> Result<T> {
    if let Err(error) = &result
        && *error != Error::Canceled
    {
        eprintln!(
            "racer: worker={} stage={stage} fatal error={error:?}",
            worker.0
        );
    }
    result
}

/// A serving listener must stay pending; shutdown permits scoped termination.
fn listener_completion(
    result: Result<()>,
    stopping: bool,
    worker: WorkerId,
    stage: &str,
) -> Result<()> {
    if !stopping {
        if let Err(error) = &result {
            eprintln!("racer: worker={} stage={stage} error={error:?}", worker.0);
        }
        result?;
        eprintln!(
            "racer: worker={} stage={stage} fatal error=listener exited while serving",
            worker.0
        );
        return Err(Error::Unavailable);
    }
    match result {
        Ok(()) | Err(Error::Canceled | Error::DeadlineExceeded) => Ok(()),
        Err(error) => Err(error),
    }
}

/// Divide aggregate resource dimensions, preserving per-operation protocol caps.
/// Replay is a single node-wide table, so every handle uses the same node cap.
#[cfg(test)]
fn partition_limits(node: &Limits, workers: usize, rdma: bool) -> Result<Limits> {
    partition_limits_with_cause(node, workers, rdma).map_err(|(_, error)| error)
}

/// Enrollment is the only authority for the Node UID. No node-bound service graph
/// exists during this single-threaded, reactor-driven bootstrap.
/// Production passes the final plan to constrain lane zero's pool before any
/// offloaded work. Unplanned fixtures can leave kernel policy unchanged.
fn bootstrap(
    config: &Config,
    node: &NodeState,
    limits: &Limits,
    startup: &RequestScope,
    ctx: &racer_io::WorkerCtx,
    plan: Option<&AffinityPlan>,
) -> Result<(NodeId, Option<String>)> {
    let Some(plan) = plan else {
        return bootstrap_on(config, node, limits, startup, ctx, None);
    };
    let iowq = plan.iowq_config(0)?;
    let original = crate::affinity::current_cpus()?;
    // The final plan is fixed before enrollment. Lane zero later reuses this
    // caller (lifecycle::run_prepared), and closing the bootstrap ring does not
    // destroy its kernel io-wq pool. Affinity registration does not migrate old
    // helpers, so install the final policy before bootstrap can create any.
    // Pinning here also keeps legacy per-NUMA pool creation on lane zero's node.
    crate::affinity::pin_cpu(plan.pairs[0].io.cpu)?;
    let result = bootstrap_on(config, node, limits, startup, ctx, Some(iowq));
    let restored = crate::affinity::set_cpus(&original).map_err(Error::from);
    result.and_then(|identity| restored.map(|()| identity))
}

fn bootstrap_on(
    config: &Config,
    node: &NodeState,
    limits: &Limits,
    startup: &RequestScope,
    ctx: &racer_io::WorkerCtx,
    iowq: Option<racer_io::ring::IowqConfig>,
) -> Result<(NodeId, Option<String>)> {
    let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
        limits.clone(),
    )));
    let reactor = Reactor::new(
        admission,
        &racer_io::Env::new(racer_io::Driver::Uring, ctx.clone()),
    );
    let reactor = Rc::new(match iowq {
        Some(iowq) => reactor.with_iowq(iowq),
        None => reactor,
    });
    let unresolved = Rc::new(Keyring::new(
        config.cluster.clone(),
        NodeId(String::new()),
        node.keys.clone(),
    ));
    let control = WorkerApplication::assemble_control(
        config,
        reactor.clone(),
        unresolved,
        Rc::new(PublicationTarget::new(
            config.cluster.clone(),
            node.publications.clone(),
            reactor.ctx().clock.clone(),
        )),
        node.inventory.clone(),
    );
    let mut operation = Box::pin(async {
        let identity = start_control(&control, reactor.clone(), startup).await?;
        let keys = Rc::new(Keyring::new(
            config.cluster.clone(),
            identity.node().clone(),
            node.keys.clone(),
        ));
        control.bind_keyring(keys)?;
        Ok((identity.node().clone(), control.block_devices()))
    });
    let result = drive_bootstrap(&reactor, Some(startup), true, operation.as_mut());
    drop(operation);
    // Fence CPU preparation before draining the reactor, on success and failure.
    let shutdown_scope = scope(&reactor.ctx().clock, config.shutdown_timeout)?;
    let mut shutdown = control.shutdown(&shutdown_scope);
    let shutdown_result = drive_bootstrap(&reactor, None, false, shutdown.as_mut());
    drop(shutdown);
    // Dropped TLS waits can still own CQEs. Cancellation is not their fence.
    let _ = startup.cancel();
    let mut drain = reactor.drain();
    drive_bootstrap(&reactor, None, false, drain.as_mut())?;
    result.and_then(|identity| shutdown_result.map(|()| identity))
}

/// Drive one bootstrap `operation` on `reactor` until it completes, parking on
/// the reactor's wake sources (completions, its wake handle, the process stop
/// eventfd, ring deadlines, and this thread's alarms) and on `scope`'s
/// deadline. With `stoppable`, a process stop ends it with `Canceled`; a
/// failed `scope` check or reactor turn ends it with that error.
fn drive_bootstrap<T>(
    reactor: &Reactor,
    scope: Option<&RequestScope>,
    stoppable: bool,
    mut operation: std::pin::Pin<&mut (dyn std::future::Future<Output = Result<T>> + '_)>,
) -> Result<T> {
    let waker = crate::drivers::thread_waker(Some(reactor.waker()?));
    let mut cx = Context::from_waker(&waker);
    loop {
        if stoppable && stop_requested() {
            return Err(Error::Canceled);
        }
        if let Some(scope) = scope {
            scope.check()?;
        }
        reactor.poll_budgeted(64)?;
        if let Poll::Ready(result) = operation.as_mut().poll(&mut cx) {
            return result;
        }
        let mut wait = reactor.next_deadline().map_or(BOOTSTRAP_MAX_PARK, |at| {
            at.saturating_duration_since(reactor.ctx().clock.now())
        });
        if let Some(recheck) = scope.and_then(racer_io::Scope::recheck_within) {
            wait = wait.min(recheck);
        }
        reactor.wait(wait.min(BOOTSTRAP_MAX_PARK))?;
    }
}

/// Longest bootstrap park; it bounds only the arithmetic, since every
/// bootstrap wait ends on a wake source or deadline first.
const BOOTSTRAP_MAX_PARK: Duration = Duration::from_secs(3600);

/// End `operation` with `Canceled` as soon as a process stop is requested.
///
/// The lifecycle driver re-polls startup periodically, so a stop request is
/// observed promptly even while the operation waits on a long control turn.
/// Dropping the operation leaves reactor and CQE fencing to normal teardown.
async fn stoppable<T>(operation: impl std::future::Future<Output = Result<T>>) -> Result<T> {
    stoppable_by(stop_requested, operation).await
}

/// [`stoppable`] with an explicit stop flag.
async fn stoppable_by<T>(
    stop: impl Fn() -> bool,
    operation: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    let mut operation = std::pin::pin!(operation);
    std::future::poll_fn(|cx| {
        if stop() {
            return Poll::Ready(Err(Error::Canceled));
        }
        operation.as_mut().poll(cx)
    })
    .await
}

/// Whether a process stop was requested since the stop handlers were installed.
fn stop_requested() -> bool {
    racer_io::signal::stop_raised()
}

/// Record a process stop request and wake parked lanes, using only a
/// signal-safe atomic store and an eventfd write.
extern "C" fn request_stop(_: libc::c_int) {
    racer_io::signal::raise_stop();
}

/// Installed handler state shared by every live [`StopSignals`] guard.
struct Installed {
    guards: usize,
    previous: Vec<(libc::c_int, libc::sigaction)>,
}

// SAFETY: sigaction records are plain process-global handler descriptions.
unsafe impl Send for Installed {}

static INSTALLED: Mutex<Installed> = Mutex::new(Installed {
    guards: 0,
    previous: Vec::new(),
});

/// Process SIGINT/SIGTERM stop handlers, shared across startup phases.
///
/// The first live guard installs the handlers and clears any stale stop request;
/// nested guards (for example the one taken by [`Application::run`] while the
/// entry point already holds one across cluster bootstrap) only share them and
/// never clear a pending stop. The last guard dropped restores the original
/// process handlers.
pub struct StopSignals(());

impl StopSignals {
    /// Install, or share already installed, stop handlers.
    pub fn install() -> Result<Self> {
        let mut installed = INSTALLED.lock().map_err(|_| Error::Internal)?;
        if installed.guards == 0 {
            racer_io::signal::stop_fd()?;
            racer_io::signal::reset_stop();
            let mut previous = Vec::new();
            for signal in [libc::SIGINT, libc::SIGTERM] {
                // SAFETY: initialized sigaction records and a signal-safe atomic handler.
                unsafe {
                    let mut action: libc::sigaction = std::mem::zeroed();
                    action.sa_sigaction = request_stop as *const () as usize;
                    libc::sigemptyset(&mut action.sa_mask);
                    let mut old = std::mem::zeroed();
                    if libc::sigaction(signal, &action, &mut old) != 0 {
                        restore(&previous);
                        return Err(Error::Io);
                    }
                    previous.push((signal, old));
                }
            }
            installed.previous = previous;
        }
        installed.guards += 1;
        Ok(Self(()))
    }

    /// Check whether a handled process signal requested shutdown.
    pub fn requested(&self) -> bool {
        stop_requested()
    }
}

impl Drop for WorkerApplication {
    /// Break the `Links` task cycle when the worker is dropped without a drain
    /// (crash, failed startup, or an aborted group), so setup tasks release
    /// their connections and admission charges, and release detached drivers.
    fn drop(&mut self) {
        if let Some(links) = &self.links {
            links.abandon_setups();
        }
        // Detached drivers retain worker services that retain this queue.
        self.drivers.abandon();
    }
}

impl Drop for StopSignals {
    fn drop(&mut self) {
        let mut installed = match INSTALLED.lock() {
            Ok(installed) => installed,
            Err(poisoned) => poisoned.into_inner(),
        };
        installed.guards = installed.guards.saturating_sub(1);
        if installed.guards == 0 {
            let previous = std::mem::take(&mut installed.previous);
            restore(&previous);
        }
    }
}

/// Restore saved process handlers in reverse installation order.
fn restore(previous: &[(libc::c_int, libc::sigaction)]) {
    for (signal, previous) in previous.iter().rev() {
        // SAFETY: restore the exact process handlers saved during installation.
        unsafe {
            libc::sigaction(*signal, previous, std::ptr::null_mut());
        }
    }
}

/// This graph is constructed on its owning worker, never sent across threads.
/// Node-level control events enter through bounded worker commands. Mutable state
/// is not implicitly made global by Arc/Mutex or by a background async runtime.
pub struct WorkerApplication {
    #[cfg(test)]
    peer_requester: Rc<Requester>,

    ingress_peers: futures::stream::FuturesUnordered<Operation<'static, ()>>,

    next_health: std::time::Instant,

    /// Next ciphertext holder sample (`racer_ciphertext_holder_bytes`).
    next_holder_sample: std::time::Instant,

    pressure: WorkerPressure,

    drivers: Rc<crate::drivers::DriverQueue>,

    http: Rc<HttpPool>,

    /// Worker identity used for routing and rollout acknowledgments.
    pub worker: WorkerId,

    runtime: WorkerRuntime,

    control: Option<Rc<Session>>,

    snapshots: Rc<PublicationTarget>,

    keys: Rc<Keyring>,

    store: Store,

    clients: Rc<ClientListeners>,

    peers: Rc<PeerServer>,

    coordinator: Rc<Coordinator>,

    metadata: Rc<MetadataService>,

    /// Same table as Fill; the worker drives abandoned work without user futures.
    flights: Rc<Flights>,

    links: Option<Rc<Links>>,

    discovered_nics: Vec<racer_wire::control::RailMapping>,

    actual_rails: Vec<racer_wire::control::RailMapping>,

    inventory_generation: u64,

    native_task: Option<Operation<'static, Vec<racer_wire::control::RailMapping>>>,

    native_retry: std::time::Instant,

    /// Consecutive failed activations, for the retry backoff.
    native_failures: u32,

    /// Managed-mode report sink, so a failed native activation can
    /// withdraw this node's RDMA rails instead of advertising rails it cannot
    /// serve. `None` outside managed mode.
    rdma_report: Option<crate::control::Report>,

    /// The rails were withdrawn after a failed activation.
    rdma_withdrawn: bool,

    /// The rails were advertised again after a withdrawal, and membership
    /// may still list none for this node until the controller republishes.
    rdma_readvertised: bool,

    /// Device losses the owner reported so far (see
    /// `rdma_verbs::Client::device_losses`), so only new ones close the round.
    rdma_losses_seen: u64,

    /// Rails lost to a removed device, as `(device, hardware key)`, until
    /// RDMA reactivates. While set, activation waits for every key to be
    /// back in sysfs and for the old round to drain.
    rdma_lost: Option<Vec<(String, String)>>,

    /// What reactivation after a device loss last waited for, as logged, so
    /// each change logs once.
    rdma_waiting: Option<String>,
    /// The native task attaches GPU landings, not activates.
    attaching_landings: bool,

    /// Since when, and as which names per lost device, sysfs has shown the
    /// lost devices back unchanged (see `RAIL_SETTLE`).
    rdma_settle: Option<(std::time::Instant, Vec<Vec<String>>)>,

    /// Reactivation attempts that found the lost devices back but unusable.
    rdma_attempts: u32,

    /// `RAIL_SETTLE`, shortened by tests.
    rail_settle: std::time::Duration,

    /// Verbs character devices in sysfs and where to create fresh nodes for
    /// them before reactivating (see `crate::rdma::refresh_char_devices`).
    /// `None` in tests, which must not create device nodes on the host.
    rdma_char_devices: Option<(std::path::PathBuf, std::path::PathBuf)>,

    /// The sysfs `(major, minor)` numbers the nodes were last refreshed for
    /// since the last device loss; `None` before the first refresh. A device
    /// that comes back with other numbers, or whose node went missing, is
    /// refreshed again. The flag records whether that refresh succeeded.
    rdma_char_refreshed: Option<(Vec<(u32, u32)>, bool)>,

    /// Next sysfs presence probe of the active rails.
    rail_probe: std::time::Instant,

    /// Where the presence probe reads RDMA devices (sysfs, or a test tree).
    rdma_sysfs: std::path::PathBuf,

    /// Next sysfs rescan for RDMA devices while none is discovered.
    rdma_rescan: std::time::Instant,

    /// Discoverable devices the last rescan saw, so each change logs once.
    rdma_rescan_seen: Option<Vec<String>>,

    /// When the rescan last saw the discoverable devices change; they are
    /// opened only once unchanged for the settle time.
    rdma_rescan_changed: std::time::Instant,

    telemetry: Rc<Telemetry>,

    directory: std::rc::Rc<WorkerDirectory>,

    node: Arc<NodeState>,

    endpoint: Option<WorkerEndpoint>,

    control_task: Option<Operation<'static, ()>>,

    keyring_task: Option<Operation<'static, ()>>,

    keyring_scope: Option<RequestScope>,

    peer_task: Option<Operation<'static, ()>>,

    writer_task: Option<Operation<'static, ()>>,

    /// Successful I/O returns its reserved slot instead of toggling shared state blindly.
    checkpoint_task: Option<Operation<'static, recovery::PeriodicOutcome>>,

    checkpoint_snapshot: Option<Operation<'static, ShardImage>>,

    checkpoint_generation: u64,

    checkpoint_completed: u64,

    checkpoint_budget: usize,

    placement: Rc<Placement>,

    candidates: Rc<CandidatePolicy>,

    ownership_maintenance: OwnershipMaintenance,

    placement_retry: std::time::Instant,

    placement_warning: Option<std::time::Instant>,

    diagnostic_task: Option<Operation<'static, ()>>,

    diagnostic_scope: Option<RequestScope>,

    diagnostics_address: std::net::SocketAddr,

    /// Root holding `disk/by-id`, reported by `/debug/hardware`.
    device_directory: std::path::PathBuf,

    listener_scope: Option<RequestScope>,

    task_scope: Option<RequestScope>,

    peer_address: std::net::SocketAddr,

    timeout: Duration,

    shutdown_timeout: Duration,

    started: bool,

    stopping: bool,

    snapshot_sequence: Option<racer_wire::control::PublicationSequence>,

    memory: Rc<MemoryCache>,

    caches: Vec<racer_wire::control::CacheDefinition>,

    slab_directory: std::path::PathBuf,

    prepared_listeners: Rc<std::cell::RefCell<Option<crate::client::listener::PreparedListeners>>>,

    /// Caches whose sockets this node binds ([`CachePublication`]).
    served_caches: ServedCaches,

    /// This node.
    local: NodeId,

    cache_prepare_task: Option<Operation<'static, ()>>,

    cache_preparing_generation: u64,

    control_scope: Option<RequestScope>,
}

/// Ownership is optional eviction guidance. Even Progress may mean the ranking
/// cache is pinned, so do not self-wake continuously or retry within one turn.
///
/// After two consecutive idle passes under the same membership the retry backs
/// off to [`OWNERSHIP_SETTLED_RETRY`]; a membership change runs the next turn
/// at once and resets the backoff.
struct OwnershipMaintenance {
    next: std::time::Instant,

    /// Membership identity observed at the last idle pass, if any.
    settled: Option<usize>,
}

/// Retry after an idle pass while membership is unchanged or unknown.
const OWNERSHIP_IDLE_RETRY: Duration = Duration::from_millis(100);

/// Retry after repeated idle passes under one membership. Recovered and newly
/// appended residents are still revisited, only less often.
const OWNERSHIP_SETTLED_RETRY: Duration = Duration::from_secs(1);

impl OwnershipMaintenance {
    /// Maintenance starting at `next` with no settled membership.
    fn new(next: std::time::Instant) -> Self {
        Self {
            next,
            settled: None,
        }
    }

    /// Advance eviction guidance at most once per scheduled maintenance turn.
    /// `membership` identifies the current published membership, if any.
    fn poll(
        &mut self,
        now: std::time::Instant,
        stopping: bool,
        membership: Option<usize>,
        refresh: impl FnOnce() -> Result<crate::topology::Maintenance>,
    ) {
        if stopping {
            return;
        }
        let changed = self.settled.is_some() && membership != self.settled;
        if changed {
            self.settled = None;
        } else if now < self.next {
            return;
        }
        let delay = match refresh() {
            Ok(crate::topology::Maintenance::Progress) => Duration::from_millis(1),
            // Missing publications and unavailable capacity must not fail reads
            // or permanently prevent a later pass over idle/recovered residents.
            Ok(crate::topology::Maintenance::Idle | crate::topology::Maintenance::Blocked) => {
                let settled = membership.is_some() && self.settled == membership;
                self.settled = membership;
                if settled {
                    OWNERSHIP_SETTLED_RETRY
                } else {
                    OWNERSHIP_IDLE_RETRY
                }
            }
            Err(_) => OWNERSHIP_IDLE_RETRY,
        };
        self.next = now + delay;
    }

    /// Limit idle waiting by the next maintenance turn unless shutdown has begun.
    fn wait_timeout(&self, now: std::time::Instant, stopping: bool, maximum: Duration) -> Duration {
        if stopping {
            maximum
        } else {
            maximum.min(self.next.saturating_duration_since(now))
        }
    }
}

#[cfg(test)]
mod ownership_maintenance_tests {
    //! Maintenance scheduling keeps progress bounded and shutdown idle.

    use super::*;
    use crate::topology::Maintenance;

    #[test]
    fn ownership_maintenance_backs_off_when_settled_and_resumes_on_membership_change() {
        let start = std::time::Instant::now();
        let mut maintenance = OwnershipMaintenance::new(start);
        let idle = || Ok(Maintenance::Idle);
        maintenance.poll(start, false, Some(1), idle);
        assert_eq!(maintenance.next, start + OWNERSHIP_IDLE_RETRY);
        let now = maintenance.next;
        maintenance.poll(now, false, Some(1), idle);
        assert_eq!(maintenance.next, now + OWNERSHIP_SETTLED_RETRY);
        // Unchanged membership waits for the settled retry.
        maintenance.poll(now, false, Some(1), || panic!("settled refresh"));
        // A membership change refreshes at once and restarts the backoff.
        let calls = std::cell::Cell::new(0);
        maintenance.poll(now, false, Some(2), || {
            calls.set(calls.get() + 1);
            Ok(Maintenance::Idle)
        });
        assert_eq!(calls.get(), 1);
        assert_eq!(maintenance.next, now + OWNERSHIP_IDLE_RETRY);
        // Errors keep the short retry.
        let now = maintenance.next;
        maintenance.poll(now, false, Some(2), || Err(Error::Unavailable));
        assert_eq!(maintenance.next, now + OWNERSHIP_IDLE_RETRY);
    }

    #[test]
    fn ownership_maintenance_bounds_progress_and_retries_idle_and_errors() {
        let start = std::time::Instant::now();
        let mut maintenance = OwnershipMaintenance::new(start);
        let calls = std::cell::Cell::new(0);
        for status in [
            Ok(Maintenance::Progress),
            Ok(Maintenance::Idle),
            Ok(Maintenance::Blocked),
            Err(Error::Unavailable),
            Err(Error::Overloaded),
        ] {
            let now = maintenance.next;
            maintenance.poll(now, false, None, || {
                calls.set(calls.get() + 1);
                status
            });
            let expected = if status == Ok(Maintenance::Progress) {
                Duration::from_millis(1)
            } else {
                Duration::from_millis(100)
            };
            assert_eq!(maintenance.next, now + expected);
            assert_eq!(
                maintenance.wait_timeout(now, false, Duration::from_secs(1)),
                expected
            );
            maintenance.poll(now, false, None, || panic!("same-turn refresh"));
            maintenance.poll(
                maintenance.next - Duration::from_nanos(1),
                false,
                None,
                || panic!("early refresh"),
            );
        }
        assert_eq!(calls.get(), 5);
        maintenance.poll(maintenance.next, true, None, || {
            panic!("refresh during shutdown")
        });
        assert_eq!(
            maintenance.wait_timeout(maintenance.next, true, Duration::from_secs(1)),
            Duration::from_secs(1)
        );
        assert_eq!(
            maintenance.wait_timeout(maintenance.next, false, Duration::from_secs(1)),
            Duration::ZERO
        );
    }
}

/// Spacing of ciphertext holder samples; each walks the memory cache and
/// the writer's pending pages once.
const HOLDER_SAMPLE_INTERVAL: Duration = Duration::from_secs(1);

/// Record one ciphertext holder sample for the worker `admission` admits for.
fn sample_ciphertext_holders(
    admission: &flow_control::Quotas<AdmissionPolicy>,
    memory: &MemoryCache,
    writer: &StoreWriter,
) {
    let (cache_idle, cache_pinned, cache_writer) =
        memory.ciphertext_held(|page, ciphertext| writer.pins_only_writer(page, ciphertext));
    let (writer_staging, writer_exclusive) = writer.ciphertext_held();
    admission
        .policy()
        .holders()
        .store(crate::admission::HolderSample {
            cache_idle,
            cache_pinned,
            cache_writer,
            writer_staging,
            writer_exclusive,
        });
}

impl WorkerApplication {
    /// This worker's time and entropy.
    fn ctx(&self) -> &racer_io::WorkerCtx {
        self.runtime.reactor.ctx()
    }

    /// All constructors below only connect dependencies. Runtime commands route
    /// listener work to page/metadata owners before any acquisition is dispatched.
    pub fn assemble(
        config: &Config,
        node: Arc<NodeState>,
        worker: WorkerId,
        runtime: WorkerRuntime,
        discovered_nics: Vec<racer_wire::control::RailMapping>,
    ) -> Result<Self> {
        let started = runtime.reactor.ctx().now();
        let metrics = node
            .metrics
            .iter()
            .find(|(id, _)| *id == worker)
            .map(|(_, metrics)| metrics.clone())
            .ok_or(Error::InvalidConfiguration)?;
        runtime.crypto.set_metrics(metrics.clone());
        runtime
            .crypto
            .set_failure_observer(node.failures.observer(worker));
        let drivers = Rc::new(crate::drivers::DriverQueue::new(1024));
        let admission = runtime.admission.clone();
        config.page_hedge.validate()?;
        let hedges = node
            .hedges
            .get_or_init(|| {
                crate::read::candidates::Hedges::new(
                    config.page_hedge,
                    node.metrics[0].1.clone(),
                    node.clock.clone(),
                )
                .expect("validated hedge config")
            })
            .for_worker(metrics.clone());
        admission
            .policy()
            .set_observer(node.failures.observer(worker));
        metrics.observe_admission(worker, admission.shared())?;
        node.ingress.install(worker, &admission)?;
        node.peer_ingress.install(worker, &admission)?;
        let reactor = runtime.reactor.clone();
        let limits = admission.policy().limits();
        let snapshots = Rc::new(PublicationTarget::new(
            config.cluster.clone(),
            node.publications.clone(),
            reactor.ctx().clock.clone(),
        ));
        let keys = Rc::new(Keyring::new(
            config.cluster.clone(),
            config.node.clone(),
            node.keys.clone(),
        ));
        let certificates = Rc::new(Certificates::new(config.cluster.clone(), keys.clone()));
        let availability = Rc::new(crate::control::Availability::new(
            node.publications.clone(),
            keys.clone(),
        ));
        let signatures = Rc::new(Signatures::new(
            keys.clone(),
            certificates.clone(),
            reactor.ctx().clone(),
        ));
        let forwarding = Rc::new(Forwarding::with_crypto(
            signatures.clone(),
            runtime.crypto.clone(),
        ));
        let credentials = Rc::new(CredentialCrypto::new(
            keys.clone(),
            admission.clone(),
            reactor.ctx().rng.clone(),
        ));
        let is_sampler = worker == node.control_worker;
        // This worker's own view of the node directory; it binds this worker's
        // coordinator when the endpoint installs.
        let directory = std::rc::Rc::new(node.workers.view());
        let node_pressure = node.pressure.clone();
        let control = if worker == node.control_worker {
            Some(Self::assemble_control(
                config,
                runtime.reactor.clone(),
                keys.clone(),
                snapshots.clone(),
                node.inventory.clone(),
            ))
        } else {
            None
        };

        let mut http = crate::http::new_pool(
            reactor.clone(),
            admission.clone(),
            limits.connections_per_neighbor.get(),
        );
        http.config_mut().tcp_nodelay = config.peer_tcp_nodelay;
        http.config_mut().secondary_cap = origin_pool_capacity(
            config.origin_connections_per_cache.get(),
            admission.limit(crate::admission::ResourceClass::OutboundConnection),
        );
        let http = Rc::new(http);
        let io = Rc::new(crate::http::new_io(
            reactor.clone(),
            crate::http::Codec::new(crate::peer::protocol::MAX_ENVELOPE_HEAD),
            admission.clone(),
            crate::model::PAGE_BYTES + 16,
        ));
        // Aligned ciphertext matches this worker's store records (device
        // alignment padded to the record unit) so pages can be written without
        // copying; file-backed slabs use the 4 KiB default.
        let buffers = BufferPool::with_alignment(
            admission.clone(),
            match node.devices.as_ref() {
                Some(plan) => {
                    crate::store::record_alignment(plan.workers[worker.0 as usize].alignment)?
                }
                None => crate::memory::default_disk_alignment(),
            },
        );
        let memory = Rc::new(MemoryCache::new(buffers.clone(), availability.clone()));
        let crypto = Rc::new(PageCrypto::new(
            keys.clone(),
            runtime.crypto.clone(),
            buffers.clone(),
        ));
        let delivery = Rc::new(
            Delivery::new(reactor.clone(), config.reader_stall_timeout)
                .with_metrics(metrics.clone()),
        );

        let store = Self::assemble_storage(
            config,
            &node,
            worker,
            &runtime,
            buffers.clone(),
            availability.clone(),
            &metrics,
        )?;
        let disk = store.reader.clone();
        let writer = store.writer.clone();

        let links = if config.enable_rdma {
            let numa = node.native.numa(worker)?.and_then(|p| p.numa_node);
            node.native.client(worker)?.map(|client| {
                Rc::new(
                    Links::new(
                        client,
                        node.native.link_node(),
                        config.node.clone(),
                        Some(reactor.clone()),
                        reactor.ctx().clone(),
                    )
                    .with_numa(numa)
                    .with_page_timeout(config.rdma_page_timeout)
                    .with_metrics(metrics.clone()),
                )
            })
        } else {
            None
        };

        let paths = Rc::new(
            Paths::with_limits(
                // Silence: the rank 0 watch's
                // allowance, and one peer attempt per ping.
                Rc::new(
                    LinkHealth::new(
                        crate::topology::LINK_HEALTH_CAPACITY,
                        runtime.reactor.ctx().clock.clone(),
                    )
                    .with_silence(config.request_timeout / 2, config.peer_attempt_timeout),
                ),
                limits.cached_paths.get(),
                limits.path_cache_bytes.get(),
                limits.active_path_searches.get(),
            )
            // A cold start bursts past the search slots; a short queue keeps those reads from
            // failing `Overloaded` (dst/MODEL.md, "Peer connection slots").
            .with_queue(::topology::DEFAULT_SEARCH_QUEUE)
            .with_peer_admission(node.peer_admission.for_worker(&metrics)),
        );
        let placement = Rc::new(Placement::with_memory_budget(
            limits.placement_cache_bytes.get(),
        ));
        let network = Rc::new(crate::peer::PeerNetwork::new(
            config.node.clone(),
            node.publications.clone(),
            reactor.ctx().clock.clone(),
        )?);
        let wire = Rc::new(crate::peer::protocol::SecurityCodec::new(
            admission.clone(),
            buffers.clone(),
        ));
        let transfers = Transfers::new(
            http.clone(),
            io.clone(),
            admission.clone(),
            wire.clone(),
            signatures.clone(),
        )
        .with_reclamation(Self::ciphertext_reclaimer(
            admission.clone(),
            memory.clone(),
            writer.clone(),
        ))
        .with_metrics(metrics.clone());
        let transfers = Rc::new(match &links {
            Some(links) => transfers.with_links(links.clone()),
            None => transfers,
        });
        let requester = Rc::new(
            Requester::new(
                paths.clone(),
                forwarding.clone(),
                transfers.clone(),
                network.clone(),
            )
            .with_metrics(metrics.clone())
            .with_observer(admission.policy().observer().clone()),
        );
        let candidates = Rc::new(
            CandidatePolicy::new(
                config.node.clone(),
                placement.clone(),
                requester.clone(),
                credentials.clone(),
                node.publications.clone(),
                reactor.ctx().clone(),
                drivers.clone(),
            )
            .with_hedges(hedges)
            .with_reactor(reactor.clone())
            .with_replica_selection(config.replica_selection)
            .with_attempt_timeout(config.peer_attempt_timeout)
            .with_rank0_hang_after(config.request_timeout / 2)
            .with_observer(admission.policy().observer().clone()),
        );
        let origin_io = Rc::new(
            io.capped(
                config
                    .limits
                    .header_bytes
                    .get()
                    .min(crate::http::MAX_HEAD_BYTES),
            ),
        );
        let adapter = OriginClient::new(
            node.publications.clone(),
            http.clone(),
            origin_io.clone(),
            admission.clone(),
            buffers.clone(),
            "/run/racer",
        )?;
        // Caches published with a native origin read Azure Blob in process;
        // every other cache keeps its origin socket.
        let azure = crate::origin::azure::AzureOrigin::new(
            crate::origin::azure::transport::PoolTransport::new(
                http.clone(),
                origin_io,
                Rc::new(crate::remote::DnsResolver::new(reactor.clone())),
                node.azure.trust.clone(),
            ),
            crate::origin::azure::tokens::AzureTokens::new(
                node.azure.tokens.clone(),
                reactor.clone(),
            ),
            node.publications.clone(),
            admission.clone(),
            buffers.clone(),
            node.azure.limits.clone(),
        );
        let origin: Rc<dyn Origin> = Rc::new(crate::origin::router::OriginRouter::new(
            node.publications.clone(),
            adapter,
            Some(azure),
        ));
        let flights = Rc::new(Flights::new(
            admission.clone(),
            availability.clone(),
            reactor.ctx().clock.clone(),
            drivers.clone(),
        ));
        let (coordinator, metadata) = Self::assemble_reads(
            config,
            snapshots.clone(),
            availability,
            delivery.clone(),
            &metrics,
            FillDependencies {
                memory: memory.clone(),
                buffers,
                disk,
                writer,
                origin: origin.clone(),
                candidates: candidates.clone(),
                flights: flights.clone(),
                crypto: crypto.clone(),
                credentials: credentials.clone(),
                admission: admission.clone(),
                metadata_owner: directory.clone(),
            },
        );
        let relay = Rc::new(Relay::new(
            paths,
            forwarding.clone(),
            requester.clone(),
            admission.clone(),
            network.clone(),
        ));
        #[cfg(not(any(test, feature = "dst")))]
        let distributed = true;
        #[cfg(any(test, feature = "dst"))]
        let distributed = runtime.reactor.sim_os().is_none();
        let peers = PeerServer::new(
            io.clone(),
            forwarding,
            admission.clone(),
            Rc::new(directory.clone()),
            relay,
            wire,
            signatures,
            node.subscriptions.clone(),
            transfers,
            crate::peer::server::Settings {
                tcp_nodelay: config.peer_tcp_nodelay,
                accept: if distributed {
                    crate::peer::server::AcceptMode::Distributed(node.peer_ingress.clone())
                } else {
                    crate::peer::server::AcceptMode::Local
                },
                request_timeout: config.request_timeout,
            },
            drivers.clone(),
        )
        .with_page_size(origin.clone())
        .with_metrics(metrics.clone());
        let peers = Rc::new(peers.with_send_tag(
            config.send_tag_pair.clone(),
            node.send_tag.clone(),
            crypto,
        ));
        let clients = Self::assemble_clients(
            config,
            &node,
            &runtime,
            coordinator.clone(),
            delivery,
            &metrics,
            distributed,
        );

        let mut telemetry = Telemetry::default();
        telemetry.send_tag = node.send_tag.clone();
        telemetry.failures = node.failures.clone();
        telemetry.metrics = metrics;
        telemetry.health = node.observations.health.clone();
        if worker == node.control_worker {
            let controller = node
                .profiling
                .get_or_init(|| crate::profiling::ProfilingController::new(config.pprof_enabled))
                .clone();
            if config.pprof_enabled {
                telemetry.profiling = Some(controller);
            }
        }
        Ok(Self {
            ingress_peers: futures::stream::FuturesUnordered::new(),
            #[cfg(test)]
            peer_requester: requester,
            http,
            drivers,
            worker,
            runtime,
            control,
            snapshots,
            keys,
            store,
            clients,
            peers,
            coordinator,
            metadata,
            flights,
            links,
            discovered_nics,
            actual_rails: Vec::new(),
            inventory_generation: 0,
            native_task: None,
            native_retry: started,
            native_failures: 0,
            rdma_report: config
                .managed_control
                .as_ref()
                .map(|managed| managed.report.clone()),
            rdma_withdrawn: false,
            rdma_readvertised: false,
            rdma_losses_seen: 0,
            rdma_lost: None,
            rdma_waiting: None,
            attaching_landings: false,
            rdma_settle: None,
            rdma_attempts: 0,
            rail_settle: native::RAIL_SETTLE,
            rdma_char_devices: (!cfg!(test)).then(|| {
                (
                    crate::rdma::SYSFS_INFINIBAND_VERBS.into(),
                    crate::rdma::DEV_CHAR.into(),
                )
            }),
            rdma_char_refreshed: None,
            rail_probe: started,
            rdma_sysfs: crate::rdma::SYSFS_INFINIBAND.into(),
            rdma_rescan: started,
            rdma_rescan_seen: None,
            rdma_rescan_changed: started,
            telemetry: Rc::new(telemetry),
            directory: directory.clone(),
            node,
            endpoint: None,
            control_task: None,
            keyring_task: None,
            keyring_scope: None,
            peer_task: None,
            writer_task: None,
            checkpoint_task: None,
            checkpoint_snapshot: None,
            checkpoint_generation: 0,
            checkpoint_completed: 0,
            checkpoint_budget: config
                .checkpoint_bytes
                .ok_or(Error::InvalidConfiguration)?
                .get(),
            placement,
            candidates,
            ownership_maintenance: OwnershipMaintenance::new(started),
            placement_retry: started,
            placement_warning: None,
            diagnostic_task: None,
            diagnostic_scope: None,
            diagnostics_address: config.diagnostics_listen,
            device_directory: config.device_directory.clone(),
            listener_scope: None,
            task_scope: None,
            peer_address: config.peer_listen,
            timeout: config.request_timeout,
            shutdown_timeout: config.shutdown_timeout,
            started: false,
            stopping: false,
            snapshot_sequence: None,
            memory,
            caches: Vec::new(),
            slab_directory: config.slab_directory.clone(),
            prepared_listeners: Rc::new(std::cell::RefCell::new(None)),
            served_caches: Rc::new(RefCell::new(None)),
            local: config.node.clone(),
            cache_prepare_task: None,
            cache_preparing_generation: 0,
            control_scope: None,
            next_health: started,
            next_holder_sample: started,
            pressure: WorkerPressure::new(
                config.memory_pressure,
                &node_pressure,
                is_sampler,
                started,
            ),
        })
    }

    /// Connect shared publication state to worker-local read and metadata services.
    fn assemble_reads(
        config: &Config,
        snapshots: Rc<PublicationTarget>,
        availability: Rc<crate::control::Availability>,
        delivery: Rc<Delivery>,
        metrics: &crate::telemetry::Metrics,
        dependencies: FillDependencies,
    ) -> (Rc<Coordinator>, Rc<MetadataService>) {
        let directory = dependencies.metadata_owner.clone();
        let candidates = dependencies.candidates.clone();
        let drivers = candidates.drivers().clone();
        let origin = dependencies.origin.clone();
        let credentials = dependencies.credentials.clone();
        let index = dependencies.writer.index().clone();
        let admission = dependencies.admission.clone();
        let fill = Rc::new(
            Fill::new(dependencies)
                .with_metrics(metrics.clone())
                .with_plaintext_wait(delivery.reactor().clone()),
        );
        let metadata = Rc::new(MetadataService::new(
            candidates,
            origin,
            credentials.clone(),
            admission.policy().limits().metadata_entries.get(),
            MetadataDependencies {
                index,
                fill: fill.clone(),
                owners: directory.clone(),
            },
        ));
        let streams = Rc::new(RangeStreams::new(
            directory.clone(),
            delivery,
            config.limits.range_window_pages.get(),
            drivers,
        ));
        let coordinator = Rc::new(Coordinator::new(
            snapshots.published.clone(),
            metadata.clone(),
            fill,
            streams,
            credentials,
            availability,
        ));
        (coordinator, metadata)
    }

    /// Compose client framing and optional distributed ingress without binding sockets.
    fn assemble_clients(
        config: &Config,
        node: &NodeState,
        runtime: &WorkerRuntime,
        coordinator: Rc<Coordinator>,
        delivery: Rc<Delivery>,
        metrics: &crate::telemetry::Metrics,
        distributed: bool,
    ) -> Rc<ClientListeners> {
        let admission = runtime.admission.clone();
        let io = Rc::new(crate::http::client_io(
            runtime.reactor.clone(),
            admission.clone(),
        ));
        let mut responses = Responses::new(io.clone(), delivery)
            .with_observer(admission.policy().observer().clone())
            .with_host_crypto(runtime.crypto.clone());
        if let Some(gpu) = node.gpu.get() {
            responses = responses.with_gpu(Rc::new(crate::gpu::GpuClient::new(gpu.clone())));
        } else if node.gpu.standby() {
            responses = responses.with_lazy_gpu(node.gpu.clone());
        }
        let responses = Rc::new(responses);
        let clients = ClientListeners::new(
            coordinator,
            RequestParser::new(config.limits.header_bytes.get()),
            responses,
            io,
            admission,
        )
        .with_request_timeout(config.request_timeout)
        .with_metrics(metrics.clone());
        Rc::new(if distributed {
            clients.with_ingress(node.ingress.clone())
        } else {
            clients
        })
    }

    /// Bind independent control feeds and durable enrollment to the serving reactor.
    fn assemble_control(
        config: &Config,
        reactor: Rc<Reactor>,
        keys: Rc<Keyring>,
        snapshots: Rc<PublicationTarget>,
        inventory: Arc<crate::rdma::Inventory>,
    ) -> Rc<Session> {
        let io = Rc::new(ReactorControlIo::new(reactor));
        let rails = RailJournal::new(inventory, config.identity_directory.clone(), io.clone());
        let enrollment = Rc::new(Enrollment::new(
            config.cluster.clone(),
            config.service_account_token.clone(),
            config
                .enrollment_directory
                .clone()
                .unwrap_or_else(|| config.identity_directory.clone()),
            io.clone(),
        ));
        let secrets = BundleInstaller::new(keys.clone());
        let control = Rc::new(Session::new(
            ControlEndpoint {
                url: config.control_endpoint.clone().unwrap_or_default(),
                trust_bundle: config.trust_bundle.clone(),
                discovered: config
                    .managed_control
                    .as_ref()
                    .map(|managed| managed.endpoints.clone()),
            },
            enrollment,
            rails,
            keys,
            secrets,
            snapshots,
        ));
        if let Some(managed) = &config.managed_control {
            control.set_report(managed.report.clone());
        }
        control
            .attach_io(io)
            .expect("valid static feed configuration");
        control
    }

    /// Compose worker storage, checkpointing, and retention without opening files.
    fn assemble_storage(
        config: &Config,
        node: &NodeState,
        worker: WorkerId,
        runtime: &WorkerRuntime,
        buffers: BufferPool,
        availability: Rc<crate::control::Availability>,
        metrics: &crate::telemetry::Metrics,
    ) -> Result<Store> {
        let limits = runtime.admission.policy().limits();
        let index = Rc::new(Index::new(
            worker,
            limits.metadata_entries.get(),
            availability.clone(),
            runtime.reactor.ctx().clock.clone(),
        ));
        index.seed_page_hash(&runtime.reactor.ctx().rng)?;
        let segment_bytes = config.segment_bytes.ok_or(Error::InvalidConfiguration)?;
        let slab_bytes = config.slab_bytes.ok_or(Error::InvalidConfiguration);
        let segments = Rc::new(page_alloc::Segments::new(segment_bytes));
        let eviction = Rc::new(SegmentClock::with_budget(
            index.clone(),
            segments.clone(),
            config.free_segment_reserve,
            crate::store::catalog::FOREGROUND_RECLAIM_BUDGET,
        ));
        let devices = node
            .devices
            .as_ref()
            .map(|plan| &plan.workers[worker.0 as usize]);
        let slabs = Rc::new(if let Some(devices) = devices {
            page_alloc::Slab::from_devices(
                devices
                    .placements
                    .iter()
                    .map(|placement| page_alloc::DevicePlacement {
                        file: placement.file.clone(),
                        offset: placement.offset,
                    })
                    .collect(),
                segment_bytes,
                crate::model::PAGE_BYTES as usize + crate::store::MAX_HEADER_BYTES + 16,
                devices.alignment,
            )?
        } else {
            page_alloc::Slab::new(
                config
                    .slab_directory
                    .join(format!("worker-{}-slab-0.dat", worker.0)),
                slab_bytes?,
                segment_bytes,
                crate::model::PAGE_BYTES as usize + crate::store::MAX_HEADER_BYTES + 16,
            )
            // Slab files are a re-fetchable cache. A checkpoint taken at the old
            // size no longer matches slab_bytes, so recovery starts this worker
            // cold. An older checkpoint taken at the new size, as after a resize
            // rollback, may still be accepted; record validation and AEAD then
            // turn its references to discarded pages into misses, as for any
            // checkpoint that outlives its payload.
            .reset_mismatched_size()
        });
        #[cfg(any(test, feature = "dst"))]
        if let Some(sim) = runtime.reactor.sim_os() {
            slabs.simulate_in(sim);
        }
        let reader = Rc::new(
            StoreReader::new(
                index.clone(),
                segments.clone(),
                slabs.clone(),
                runtime.admission.clone(),
                runtime.reactor.clone(),
                buffers,
            )
            .with_metrics(metrics.clone()),
        );
        let writer = Rc::new(
            StoreWriter::new(
                index.clone(),
                segments.clone(),
                slabs,
                runtime.admission.clone(),
                runtime.reactor.clone(),
                availability,
            )
            .with_metrics(metrics.clone())
            .with_disk_groups(match devices {
                Some(devices) => devices.disk_groups.clone(),
                None => vec![(
                    format!("file:worker-{}-slab-0.dat", worker.0).into(),
                    (slab_bytes? / segment_bytes) as usize,
                )],
            }),
        );
        let disk_page_entries = match devices {
            Some(devices) => devices.page_entries,
            None => {
                let entries = config
                    .disk_page_entries
                    .ok_or(Error::InvalidConfiguration)?;
                (entries.get() / node.count).max(1)
            }
        };
        writer.configure(
            runtime.admission.clone(),
            eviction.clone(),
            limits.queue_entries.get(),
            disk_page_entries,
        )?;
        // Install once before Fill attaches current-membership ownership. The
        // writer, index, and segment clock all consult this same worker policy.
        writer.set_retention(Rc::new(crate::retention::Retention::configured(
            config.admission_history_per_worker(node.count)?,
            config.admission_period,
            config.admission_mode == crate::config::AdmissionMode::SecondSight,
            runtime.reactor.ctx().clock.clone(),
        )?));
        // Disk shares use the same priority table as memory flow control.
        writer
            .retention()
            .set_weights(runtime.admission.policy().weights().clone());
        metrics.observe_retention(writer.retention().snapshot());
        Ok(Store {
            reader,
            writer,
            checkpoint: Rc::new(
                Checkpointer::new(
                    config.slab_directory.clone(),
                    index.clone(),
                    segments.clone(),
                )
                .with_layout(
                    devices.map_or(crate::store::checkpoint::FILE_LAYOUT_DIGEST, |d| d.digest),
                ),
            ),
            recovery: Recovery::new(config.slab_directory.clone(), index, segments),
            eviction,
        })
    }

    /// Reclaim idle ciphertext owners to make room for a reservation. Idle
    /// pooled buffers are charged to the Pool class, not Ciphertext, so they
    /// are left to the pool's own sizing.
    fn ciphertext_reclaimer(
        admission: Rc<flow_control::Quotas<AdmissionPolicy>>,
        memory: Rc<MemoryCache>,
        writer: Rc<StoreWriter>,
    ) -> impl Fn(&racer_wire::control::CacheId, usize) {
        move |cache, amount| {
            let class = crate::admission::ResourceClass::Ciphertext;
            for _ in 0..2 {
                let Some((owner, bytes)) = admission.reclamation(cache, class, amount) else {
                    break;
                };
                // Global pressure takes over-share caches' idle bytes first.
                memory.reclaim(
                    class,
                    owner.as_ref(),
                    bytes,
                    |cache| admission.excess(cache, class),
                    |page, ciphertext| writer.discard_idle_copy(page, ciphertext),
                    |cache, bytes| writer.reclaim_ciphertext(cache, bytes),
                );
            }
        }
    }

    /// Apply accepted cache removals and retire incompatible local native resources.
    fn refresh_snapshot(&mut self, current_scope: &RequestScope) -> Result<()> {
        self.refresh_inventory()?;
        let snapshot = self.snapshots.current()?;
        if self
            .snapshot_sequence
            .is_some_and(|sequence| sequence != snapshot.sequence)
            && self.native_task.is_some()
        {
            self.native_task.take();
            self.close_native();
        }
        if !self.actual_rails.is_empty() {
            let registered = self
                .runtime
                .admission
                .limit(crate::admission::ResourceClass::Registered);
            let compatible = self.native_publication().is_ok_and(|published_rails| {
                native::rails_compatible(published_rails, &self.actual_rails, registered)
            });
            if !compatible {
                self.close_native();
                self.actual_rails.clear();
            }
        }
        if self.snapshot_sequence == Some(snapshot.sequence) {
            return Ok(());
        }
        if let Some(links) = &self.links {
            links.retain_edges(&snapshot.membership);
        }
        let removed: std::collections::HashSet<_> = self
            .caches
            .iter()
            .filter(|old| !snapshot.caches.contains(&old.id))
            .map(|old| old.id.clone())
            .collect();
        self.memory.remove_caches(&removed)?;
        self.store.writer.remove_caches(&removed)?;
        // Passthrough caches drop whatever this worker retained for them,
        // including records left from before a restart. Reads observe each
        // publication directly, but this worker may skip intermediate ones
        // (passthrough, cached, passthrough), so purge on every changed
        // snapshot rather than only on an observed transition. Purges are
        // idempotent and passthrough reads retain nothing, so repeats are safe.
        // All passthrough caches are purged together so each table is scanned
        // once per snapshot rather than once per cache.
        let passthrough: std::collections::HashSet<_> = snapshot
            .caches
            .iter()
            .filter(|new| new.mode.passthrough())
            .map(|new| new.id.clone())
            .collect();
        self.memory.remove_caches(&passthrough)?;
        self.store.writer.remove_caches(&passthrough)?;
        // Prefetch tickets end with their cache: a passthrough switch cancels
        // them with `passthrough`, and removal, a UID change (a new cache
        // id), or this node leaving the cache's pool with `cache_removed`.
        self.node.workers.prefetch.passthrough_caches(&passthrough);
        self.node
            .workers
            .prefetch
            .retain_caches(|cache| prefetch_keeps(&snapshot, &self.local, cache));
        current_scope.check()?;
        // Priority changes apply live: memory shares are recomputed now, disk
        // shares on the next ranking pass.
        let admission = &self.runtime.admission;
        if admission.policy().weights().update(&snapshot.caches) {
            admission.reweigh();
        }
        self.caches = snapshot.caches.to_vec();
        self.snapshot_sequence = Some(snapshot.sequence);
        Ok(())
    }

    /// Advance bounded service work under this worker's environment and driver queue.
    /// Any error here ends the worker group and the process, so each stage names
    /// itself in the log before the error propagates.
    fn poll_services(&mut self, cx: &mut Context<'_>, work_budget: usize) -> Result<()> {
        if work_budget == 0 {
            return Ok(());
        }
        if let Some(hedges) = self.node.hedges.get().filter(|hedges| hedges.enabled()) {
            hedges.poll();
        }
        let worker = self.worker;
        let budget = work_budget.min(64);
        stage_result(worker, "native", self.poll_native(cx))?;
        let now = self.ctx().now();
        if !self.stopping
            && now >= self.placement_retry
            && let Ok(snapshot) = self.snapshots.current()
        {
            let status = self.placement.maintain(&snapshot.membership);
            self.observe_placement_maintenance(status, now, cx);
        }
        // Independent of placement.maintain being Idle: recovered residents and
        // changed membership need periodic refresh even without foreground reads.
        let membership = self
            .snapshots
            .current()
            .ok()
            .map(|snapshot| std::sync::Arc::as_ptr(&snapshot.membership) as usize);
        self.ownership_maintenance
            .poll(now, self.stopping, membership, || {
                self.candidates.refresh_ownership(self.store.writer.index())
            });
        if !self.stopping {
            self.coordinator.poll_offers(now);
        }
        stage_result(worker, "checkpoint", self.poll_checkpoint(cx))?;
        stage_result(worker, "ingress", self.poll_ingress(cx, budget))?;
        self.http.poll_waiters(budget);
        self.poll_pressure(now);
        self.maintain_pools(now);
        // Expire metadata before advancing peer/listener tasks.
        self.metadata.poll_deadlines(self.ctx().now(), budget);
        if !self.stopping {
            let prepared = self.poll_cache_preparation(cx);
            stage_result(worker, "cache-preparation", prepared)?;
        }
        self.poll_listeners(cx, budget)?;
        stage_result(worker, "writer", self.poll_writer(cx))?;
        if !self.stopping {
            stage_result(worker, "control", self.poll_control(cx))?;
            let refreshed = scope(&self.ctx().clock, self.timeout)
                .and_then(|turn| self.refresh_snapshot(&turn));
            stage_result(worker, "snapshot-refresh", refreshed)?;
        }
        let now = self.ctx().now();
        if now >= self.next_health {
            self.observe_memory(now);
            self.sample_ciphertext_holders(now);
            self.reclaim_cache_under_pressure();
            stage_result(worker, "health", self.observe_health())?;
            self.next_health = now + Duration::from_millis(100);
        }
        Ok(())
    }

    /// Advance demand sizing of the idle staging and aligned pools.
    /// Each pool is O(1) until its observation window elapses.
    fn maintain_pools(&self, now: std::time::Instant) {
        self.store.writer.maintain_staging(now);
        // Under memory pressure, expire idle cache entries first so their
        // buffers reach the pools before those decay. At Normal, entries stay
        // until reservation, headroom, or pressure reclaim needs their space.
        let level = self.pressure.responder.level();
        if crate::pressure::pressure_actions(level).expire_idle_cache {
            self.memory.expire_idle(now);
        }
        // Drop pages whose key left the keyring, a bounded batch per turn.
        self.memory
            .sweep_unavailable(racer_core::cache::EXPIRY_BATCH);
        let index = self.store.writer.index();
        index.sweep_unavailable(racer_core::cache::EXPIRY_BATCH);
        // Release expired hard holds, a bounded batch per turn.
        index.expire_holds(racer_core::cache::EXPIRY_BATCH);
        self.memory.buffers().maintain_idle_buffers(now);
    }

    /// Sample memory pressure on the sampling worker, then apply any level
    /// change on this worker. O(1) between samples and level changes.
    fn poll_pressure(&mut self, now: std::time::Instant) {
        let Some(shared) = self.pressure.shared.clone() else {
            return;
        };
        if let Some(monitor) = self.pressure.monitor.as_mut() {
            let from = monitor.level();
            let changed = monitor.poll(now);
            let level = monitor.level();
            if let Some(level) = changed {
                let sample = monitor.last_sample().copied().unwrap_or_default();
                eprintln!(
                    "racer: worker={} stage=memory-pressure from={from:?} to={level:?} cgroup_current_bytes={} cgroup_limit_bytes={} psi_some_avg10={} resident_bytes={}",
                    self.worker.0,
                    sample.current.map_or(-1, |v| v as i128),
                    sample.limit.map_or(-1, |v| v as i128),
                    sample.some_avg10.unwrap_or(-1.0),
                    sample.resident.map_or(-1, |v| v as i128),
                );
                let metrics = &self.telemetry.metrics;
                metrics.record(crate::telemetry::Event::MemoryPressureTransitions, 1);
                metrics.set_gauge(crate::telemetry::Gauge::MemoryPressureLevel, level as u64);
            }
            let entered = changed.is_some_and(|level| level > from);
            if self.pressure.trims.due(now, level, entered) {
                crate::pressure::trim_allocator();
                self.telemetry
                    .metrics
                    .record(crate::telemetry::Event::AllocatorTrims, 1);
            }
        }
        if let Some(transition) = self.pressure.responder.on_level(shared.level()) {
            self.apply_pressure(transition, now);
        }
    }

    /// Apply one worker-local level change: set the pressure both idle pools
    /// size for and, when severity rose, drop retained idle buffers and
    /// connections.
    fn apply_pressure(&self, transition: crate::pressure::Transition, now: std::time::Instant) {
        let actions = transition.actions;
        self.set_pool_pressure(actions.pool_pressure);
        if transition.reclaim {
            if actions.reclaim_idle_buffers {
                self.memory.buffers().reclaim_idle_buffers();
                self.store.writer.reclaim_idle_buffer();
                self.maintain_pools(now);
            }
            if actions.clear_idle_connections {
                self.http.release_idle();
            }
        }
    }

    /// While Critical, release a bounded number of idle memory-cache quanta.
    /// The cache holds only ciphertext; entries whose ciphertext is still
    /// referenced by readers or queued writes are never evicted.
    fn reclaim_cache_under_pressure(&self) {
        let level = self.pressure.responder.level();
        let quanta = crate::pressure::pressure_actions(level).reclaim_cache_quanta;
        if quanta == 0 {
            return;
        }
        for _ in 0..quanta {
            let released = self.memory.reclaim_idle(
                crate::admission::ResourceClass::Ciphertext,
                None,
                usize::MAX,
                |_, _| 0,
            );
            if released == 0 {
                break;
            }
        }
        self.memory.buffers().reclaim_idle_buffers();
    }

    /// Attribute this worker's ciphertext charges to the memory cache and
    /// disk writer at most once per [`HOLDER_SAMPLE_INTERVAL`]. Admission
    /// rejections and `/metrics` read the latest sample.
    fn sample_ciphertext_holders(&mut self, now: std::time::Instant) {
        if now < self.next_holder_sample {
            return;
        }
        self.next_holder_sample = now + HOLDER_SAMPLE_INTERVAL;
        sample_ciphertext_holders(&self.runtime.admission, &self.memory, &self.store.writer);
    }

    /// Publish this worker's staging and page buffer pools and, on the sampling worker, the
    /// process memory sample at most once per second.
    fn observe_memory(&mut self, now: std::time::Instant) {
        let metrics = &self.telemetry.metrics;
        metrics.observe_staging_pool(self.worker, self.store.writer.staging_pool_stats());
        metrics.observe_buffer_pool(self.worker, self.memory.buffers().pool_stats());
        if !self.pressure.samples_memory || now < self.pressure.next_memory_sample {
            return;
        }
        self.pressure.next_memory_sample = now + crate::pressure::SAMPLE_INTERVAL;
        // cgroup fields come from the monitor's last sample; RSS is read fresh
        // because the monitor backs off to 30 s when the cgroup is unavailable.
        let cgroup = self.pressure.monitor.as_ref().and_then(|m| m.last_sample());
        let memory = crate::telemetry::ProcessMemory {
            resident: crate::pressure::sample_resident(),
            ..cgroup.map(Into::into).unwrap_or_default()
        };
        metrics.observe_memory(memory);
    }

    /// Set the memory pressure every idle pool sizes for. The registered RDMA
    /// pools are node-wide; every worker sees the same level, so setting it
    /// from each is idempotent.
    pub(crate) fn set_pool_pressure(&self, pressure: page_alloc::Pressure) {
        self.store.writer.set_staging_pressure(pressure);
        self.memory.buffers().set_idle_pressure(pressure);
        if let Some(links) = &self.links {
            links.set_pool_pressure(pressure);
        }
    }

    /// Idle statistics of the staging slab pool.
    #[cfg(test)]
    pub(crate) fn staging_pool_stats(&self) -> flow_control::PoolStats {
        self.store.writer.staging_pool_stats()
    }

    /// Idle and trimming counters of this worker's buffer pool.
    #[cfg(test)]
    pub(crate) fn buffer_pool_stats(&self) -> page_alloc::PoolStats {
        self.memory.buffers().pool_stats()
    }

    /// Schedule placement progress or back off pinned capacity with a bounded warning rate.
    fn observe_placement_maintenance(
        &mut self,
        status: crate::topology::Maintenance,
        now: std::time::Instant,
        cx: &mut Context<'_>,
    ) {
        match status {
            crate::topology::Maintenance::Progress => cx.waker().wake_by_ref(),
            crate::topology::Maintenance::Idle => (),
            crate::topology::Maintenance::Blocked => {
                // Foreground requests release pinned rankings. Back off background
                // work and rate-limit the capacity diagnostic, not request service.
                self.placement_retry = now + Duration::from_millis(100);
                if self
                    .placement_warning
                    .is_none_or(|last| now.duration_since(last) >= Duration::from_secs(60))
                {
                    eprintln!(
                        "racer: worker={} stage=placement-maintenance status=blocked retry_ms=100 action=check-inflight-requests-or-increase-RACER_PLACEMENT_CACHE_BYTES",
                        self.worker.0
                    );
                    self.placement_warning = Some(now);
                }
            }
        }
    }

    /// Admit a bounded batch of handed-off connections and poll active peer work.
    fn poll_ingress(&mut self, cx: &mut Context<'_>, budget: usize) -> Result<()> {
        if !self.stopping {
            let mut clients = self
                .node
                .ingress
                .pop_batch::<64>(self.worker, cx.waker(), budget)?;
            let mut peers =
                self.node
                    .peer_ingress
                    .pop_batch::<64>(self.worker, cx.waker(), budget)?;
            // A handoff's earlier publication wake can already be consumed.
            // A full batch may leave accepted ingress unvisited this turn;
            // preserve that readiness for the owner and the inline decision.
            let batch = budget.min(64);
            if batch != 0 && (clients[batch - 1].is_some() || peers[batch - 1].is_some()) {
                cx.waker().wake_by_ref();
            }
            // Take items in place: moving whole batches through iterator adapters
            // copies both arrays on every poll, even when the queues are empty.
            for accepted in clients
                .iter_mut()
                .chain(peers.iter_mut())
                .filter_map(Option::take)
            {
                let connection =
                    crate::http::from_reserved(accepted.fd.into(), accepted.reservation);
                // Isolated retirement failures must not terminate listener service.
                if let crate::admission::Kind::Retirement(authorization) = accepted.kind {
                    match connection {
                        Ok(connection) => {
                            self.clients.install_retirement(connection, authorization)?;
                        }
                        Err(error) => eprintln!(
                            "racer: stage=client-retirement operation=from-reserved error={error}"
                        ),
                    }
                    continue;
                }
                let connection = connection?;
                match accepted.kind {
                    crate::admission::Kind::Client(cache, retired) => {
                        self.clients
                            .install_connection(connection, cache, retired)?;
                    }
                    crate::admission::Kind::Retirement(_) => unreachable!("handled above"),
                    crate::admission::Kind::Peer => {
                        let peers = self.peers.clone();
                        let scope = self.task_scope.clone().ok_or(Error::Unavailable)?;
                        self.ingress_peers.push(Box::pin(async move {
                            let mut connection = connection;
                            loop {
                                connection = peers.serve_connection(connection, &scope).await?;
                                if !connection.is_reusable() {
                                    return Ok(());
                                }
                            }
                        }));
                    }
                }
            }
        }
        for _ in 0..budget {
            use futures::Stream;
            if !matches!(
                std::pin::Pin::new(&mut self.ingress_peers).poll_next(cx),
                Poll::Ready(Some(_))
            ) {
                break;
            }
        }
        Ok(())
    }

    /// Advance listeners, read flights, and native transfers while observing failures.
    fn poll_listeners(&mut self, cx: &mut Context<'_>, budget: usize) -> Result<()> {
        if let Some(result) = poll_task(&mut self.diagnostic_task, cx) {
            listener_completion(result, self.stopping, self.worker, "diagnostic-service")?;
        }
        if let Some(endpoint) = &mut self.endpoint {
            endpoint.poll(cx, budget).inspect_err(|error| {
                eprintln!(
                    "racer: worker={} stage=worker-endpoint error={error:?}",
                    self.worker.0
                );
            })?;
        }
        stage_result(
            self.worker,
            "read-flights",
            self.flights.poll_with_context(cx, budget),
        )?;
        self.clients
            .poll_budgeted(cx, budget)
            .inspect_err(|error| {
                eprintln!(
                    "racer: worker={} stage=client-listeners error={error:?}",
                    self.worker.0
                );
            })?;
        if let Some(links) = &self.links {
            links.poll(cx);
        }
        if let Some(result) = poll_task(&mut self.peer_task, cx) {
            listener_completion(result, self.stopping, self.worker, "peer-listener")?;
        }
        Ok(())
    }

    /// Drive queued writes unless a periodic checkpoint is waiting for its cut.
    fn poll_writer(&mut self, cx: &mut Context<'_>) -> Result<()> {
        // `Error::FlightFull` is not listed: it comes only from peer responses,
        // which the store writer never issues.
        if let Some(result) = poll_task(&mut self.writer_task, cx)
            && !matches!(
                result,
                Err(Error::Io
                    | Error::Os(_)
                    | Error::Unavailable
                    | Error::Overloaded
                    | Error::MissingKey
                    | Error::Canceled
                    | Error::DeadlineExceeded)
            )
        {
            result?;
        }
        // A periodic cut fences new batches only until this worker's own
        // snapshot is taken: the snapshot then thaws appends while segment
        // reuse stays frozen through publication.
        let checkpoint_waiting = self.node.periodic_checkpoint.lock().is_ok_and(|cut| {
            cut.blocks_writer_before(self.checkpoint_generation)
                || self.checkpoint_snapshot.is_some()
        });
        // A pending cut also stops an active batch from refilling, so this
        // worker can vote once its in-flight writes drain.
        self.store.writer.set_refill_fence(checkpoint_waiting);
        if !checkpoint_waiting
            && self.writer_task.is_none()
            && self.store.writer.can_start_progress()
            && self.store.writer.pending_count() != 0
        {
            let writer = self.store.writer.clone();
            let write_scope = scope(&self.ctx().clock, self.timeout)?;
            self.writer_task = Some(Box::pin(async move {
                writer
                    .progress_pipelined(
                        crate::store::WRITER_WINDOW,
                        crate::store::WRITER_CALL_WRITES,
                        &write_scope,
                    )
                    .await
                    .map(|_| ())
            }));
        }
        Ok(())
    }

    /// Advance publication and renewal work without blocking the independent key feed.
    fn poll_control(&mut self, cx: &mut Context<'_>) -> Result<()> {
        // Raw filesystem errno and uncertain publication outcomes are not blanket
        // retries: the owner must reconcile namespace state before another mutation.
        self.poll_keyring(cx)?;
        if let Some(result) = poll_task(&mut self.control_task, cx)
            && !result.is_err_and(transient)
        {
            result?;
        }
        if self.control_task.is_none()
            && let Some(control) = &self.control
        {
            let control = control.clone();
            let turn = scope(
                &self.ctx().clock,
                racer_wire::control::POLL_WAIT + Duration::from_secs(10),
            )?;
            self.control_scope = Some(turn.clone());
            self.control_task = Some(Box::pin(async move { control.progress(&turn).await }));
        }
        Ok(())
    }

    /// Keep one scoped keyring turn active and preserve nontransient failures.
    fn poll_keyring(&mut self, cx: &mut Context<'_>) -> Result<()> {
        if let Some(result) = poll_task(&mut self.keyring_task, cx)
            && !result.is_err_and(transient)
        {
            result?;
        }
        if self.keyring_task.is_none()
            && let Some(control) = &self.control
        {
            let control = control.clone();
            let turn = scope(&self.ctx().clock, Duration::from_secs(80))?;
            self.keyring_scope = Some(turn.clone());
            self.keyring_task = Some(Box::pin(
                async move { control.keyring_progress(&turn).await },
            ));
        }
        Ok(())
    }

    /// Fence control preparation and release this worker's remaining service owners.
    pub fn shutdown<'a>(&'a mut self, shutdown_scope: &'a RequestScope) -> Operation<'a, ()> {
        Box::pin(async move {
            self.stop_profiling(shutdown_scope).await?;
            self.control_task.take();
            self.keyring_task.take();
            if let Some(control) = &self.control {
                control.shutdown(shutdown_scope).await?;
            }
            if let Some(endpoint) = &mut self.endpoint {
                endpoint.uninstall()?;
            }
            self.endpoint.take();
            self.store.checkpoint.finish_snapshot();
            self.started = false;
            self.telemetry
                .health
                .transition_at(crate::telemetry::State::Stopped, self.node.clock.now())?;
            Ok(())
        })
    }

    async fn stop_profiling(&self, deadline: &RequestScope) -> Result<()> {
        if self.worker == self.node.control_worker
            && let Some(profiling) = self.node.profiling.get()
        {
            profiling.stop();
            let timer = ReactorControlIo::new(self.runtime.reactor.clone());
            while !profiling.poll_stopped() {
                // Notification can precede thread exit. Recheck the join fence
                // with a bounded kernel timer, not a blocking join or self-wake.
                timer
                    .sleep(self.ctx().now() + Duration::from_millis(10), deadline)
                    .await?;
            }
        }
        Ok(())
    }
}

impl Application {
    /// Resolve `RACER_ENABLE_GPU` into the process GPU slot; see
    /// [`gpu_slot`].
    fn gpu_slot(&self) -> Result<Arc<crate::gpu_slot::GpuSlot>> {
        gpu_slot(
            &self.config,
            cfg!(feature = "cuda"),
            self.node.metrics[0].1.gpu_shared(),
            self.config
                .enable_rdma
                .then(|| self.node.native.link_node()),
            Box::new(racer_gpu::Gpu::load),
        )
    }

    /// Allocate paired worker resources once before building service lanes.
    /// With a plan, crypto helpers on one NUMA node share their queued jobs.
    fn prepare_workers(&self, plan: Option<&AffinityPlan>) -> Result<()> {
        let mut resources = crate::worker::Resources::new(
            self.limits.clone(),
            self.node
                .metrics
                .iter()
                .map(|(worker, _)| *worker)
                .collect(),
            1,
            self.ctx.clone(),
        )?;
        if let Some(plan) = plan {
            resources = resources.with_iowq(plan)?;
            resources.share_crypto(plan.crypto_share_keys())?;
        }
        self.resources
            .set(resources)
            .map_err(|_| Error::InvalidConfiguration)
    }

    /// Build one worker-local service graph from the node's shared authorities.
    fn build(
        &self,
        worker: WorkerId,
        runtime: WorkerRuntime,
    ) -> Result<Box<dyn crate::lifecycle::Service<RequestScope>>> {
        let application = WorkerApplication::assemble(
            &self.config,
            self.node.clone(),
            worker,
            runtime,
            self.discovered_nics.clone(),
        )?;
        Ok(Box::new(application))
    }

    /// Build the crypto service. The RDMA owner runs on its own thread.
    fn build_crypto(
        &self,
        _worker: WorkerId,
        runtime: CryptoRuntime,
    ) -> Result<Box<dyn crate::lifecycle::Service<RequestScope>>> {
        Ok(Box::new(PageCryptoEngine::new(runtime)))
    }
}

/// Teardown runs the configured drain, then control shutdown, fences, and
/// the shutdown phase, so it gets the drain budget plus the fixed lifecycle
/// budget. A shorter fixed deadline would fail a drain the operator allowed.
fn teardown_budget(shutdown_timeout: Duration) -> Duration {
    shutdown_timeout.saturating_add(crate::worker::LIFECYCLE_TIMEOUT)
}

impl crate::lifecycle::Factory<RequestScope> for Application {
    fn build_lane(&self, lane: usize) -> Result<Box<dyn crate::lifecycle::Service<RequestScope>>> {
        self.resources
            .get()
            .ok_or(Error::InvalidConfiguration)?
            .build_lane(lane, |worker, runtime| self.build(worker, runtime))
    }

    fn build_helper(
        &self,
        lane: usize,
    ) -> Result<Box<dyn crate::lifecycle::Service<RequestScope>>> {
        self.resources
            .get()
            .ok_or(Error::InvalidConfiguration)?
            .build_helper(lane, |worker, runtime| self.build_crypto(worker, runtime))
    }

    fn abandon_lane(&self, lane: usize) -> Result<()> {
        self.resources
            .get()
            .ok_or(Error::InvalidConfiguration)?
            .abandon_lane(lane)
    }

    fn teardown_scope(&self, startup: &RequestScope) -> RequestScope {
        scope(
            startup.clock(),
            teardown_budget(self.config.shutdown_timeout),
        )
        .unwrap_or_else(|_| startup.clone())
    }
}

impl crate::lifecycle::Service<RequestScope> for WorkerApplication {
    fn has_runnable_work(&self) -> bool {
        // Raw tasks have all been polled by poll_services and propagate wakes
        // to its context. Conservatively exclude schedulers with opaque ready
        // queues and maintenance that may create an unpolled task at turn end.
        self.control.is_some()
            || self.writer_task.is_some()
            || self.store.writer.pending_count() != 0
            || self.cache_prepare_task.is_some()
            || self.checkpoint_task.is_some()
            || self.checkpoint_snapshot.is_some()
            || self.native_task.is_some()
            || !self.ingress_peers.is_empty()
            || self.links.as_ref().is_some_and(|links| links.setups() != 0)
            || self.drivers.has_runnable_work()
            || self
                .endpoint
                .as_ref()
                .is_some_and(WorkerEndpoint::has_runnable_work)
            || self.clients.has_runnable_work()
            || self.wait_timeout(Duration::MAX).is_zero()
    }

    fn wait_timeout(&self, maximum: Duration) -> Duration {
        let maximum =
            self.ownership_maintenance
                .wait_timeout(self.ctx().now(), self.stopping, maximum);
        self.metadata
            .next_deadline()
            .into_iter()
            .chain(self.flights.next_deadline())
            .chain(
                self.endpoint
                    .as_ref()
                    .and_then(WorkerEndpoint::next_deadline),
            )
            .min()
            .map_or(maximum, |deadline| {
                maximum.min(deadline.saturating_duration_since(self.ctx().now()))
            })
    }

    fn start<'a>(&'a mut self, scope: &'a RequestScope) -> Operation<'a, ()> {
        WorkerApplication::start(self, scope)
    }

    fn poll_budgeted(&mut self, cx: &mut Context<'_>, work_budget: usize) -> Result<()> {
        if !self.started {
            return Err(Error::Unavailable);
        }
        self.poll_services(cx, work_budget)
    }

    fn stop_admission(&mut self) -> Result<()> {
        self.stopping = true;
        if let Some(profiling) = self.node.profiling.get() {
            profiling.stop();
        }
        self.node.ingress.close(self.worker);
        self.node.peer_ingress.close(self.worker);
        if let Some(scope) = &self.task_scope {
            scope.cancel()?;
        }
        self.cache_prepare_task.take();
        self.prepared_listeners.borrow_mut().take();
        let now = self.node.clock.now();
        if self.telemetry.health.state_at(now)? != crate::telemetry::State::Stopped {
            self.telemetry
                .health
                .transition_at(crate::telemetry::State::Draining, now)?;
        }
        self.clients.stop_admission();
        if let Some(endpoint) = &self.endpoint {
            endpoint.stop_admission();
        }
        if let Some(scope) = &self.listener_scope {
            scope.cancel()?;
        }
        if let Some(control) = &self.control {
            control.stop();
        }
        self.control_task.take();
        if let Some(scope) = self.keyring_scope.take() {
            scope.cancel()?;
        }
        self.keyring_task.take();
        Ok(())
    }

    fn drain<'a>(&'a mut self, _scope: &'a RequestScope) -> Operation<'a, ()> {
        Box::pin(async move {
            self.stop_admission()?;
            let deadline = scope(&self.ctx().clock, self.shutdown_timeout)?;
            self.stop_profiling(&deadline).await?;
            if let Some(control) = &self.control {
                control.shutdown(&deadline).await?;
            }
            let clients = self.clients.clone();
            let flights = self.flights.clone();
            let fence_scope = untimed(&self.ctx().clock)?;
            let mut client_drain = clients.drain(&deadline);
            let mut flight_drain = flights.drain(&fence_scope);
            let mut clients_done = false;
            let mut flights_done = false;
            let mut first_error = None;
            std::future::poll_fn(|cx| {
                if deadline.check().is_err()
                    && let Err(error) = self.store.writer.cancel_pending_writes()
                {
                    first_error.get_or_insert(error);
                }
                if let Err(error) = self.poll_services(cx, 64) {
                    first_error.get_or_insert(error);
                }
                if !clients_done && let Poll::Ready(result) = client_drain.as_mut().poll(cx) {
                    if let Err(error) = result {
                        first_error.get_or_insert(error);
                    }
                    clients_done = true;
                }
                if !flights_done && let Poll::Ready(result) = flight_drain.as_mut().poll(cx) {
                    if let Err(error) = result {
                        first_error.get_or_insert(error);
                    }
                    flights_done = true;
                }
                if let Some(endpoint) = &mut self.endpoint {
                    let mut drain = endpoint.drain(&deadline);
                    if let Poll::Ready(Err(error)) = drain.as_mut().poll(cx) {
                        first_error.get_or_insert(error);
                    }
                }
                if clients_done
                    && flights_done
                    && self.clients.active_connections() == 0
                    && self
                        .endpoint
                        .as_ref()
                        .is_none_or(WorkerEndpoint::is_drained)
                    && self.peer_task.is_none()
                    && self.ingress_peers.is_empty()
                    && self.writer_task.is_none()
                    && self.checkpoint_task.is_none()
                    && self.checkpoint_snapshot.is_none()
                    && self.checkpoint_generation == 0
                    && self.store.writer.is_idle()
                {
                    Poll::Ready(())
                } else {
                    cx.waker().wake_by_ref();
                    Poll::Pending
                }
            })
            .await;
            if let Some(links) = &self.links {
                links.drain().await?;
            }
            if let Some(scope) = &self.diagnostic_scope {
                scope.cancel()?;
            }
            std::future::poll_fn(|cx| match poll_task(&mut self.diagnostic_task, cx) {
                Some(Ok(()) | Err(Error::Canceled | Error::DeadlineExceeded)) | None
                    if self.diagnostic_task.is_none() =>
                {
                    Poll::Ready(Ok(()))
                }
                Some(Err(error)) => Poll::Ready(Err(error)),
                _ => Poll::Pending,
            })
            .await?;
            if let Some(error) = first_error {
                self.node
                    .checkpoint
                    .lock()
                    .map_err(|_| Error::Unavailable)?
                    .fail(error);
                return Err(error);
            }
            if self.started {
                self.checkpoint(&deadline).await?;
            }
            Ok(())
        })
    }

    fn shutdown<'a>(&'a mut self, scope: &'a RequestScope) -> Operation<'a, ()> {
        WorkerApplication::shutdown(self, scope)
    }
}

/// Control-worker projection and local resources for a registered-worker rollout.
pub(crate) struct CachePublication {
    node: Arc<NodeState>,

    listeners: Rc<RefCell<Option<PreparedListeners>>>,

    capacity: usize,

    /// Generation, proposed definitions, and the definitions this node serves.
    proposal: RefCell<Option<CacheProposal>>,

    /// This node, or `None` to serve every cache (fixtures without a membership).
    local: Option<NodeId>,

    /// Caches whose client and origin sockets the control worker binds: those whose
    /// pool has this node. Shared with the control worker's listener preparation.
    served: ServedCaches,
}

/// Rollout generation, proposed definitions, and served definitions.
type CacheProposal = (u64, Arc<Vec<CacheDefinition>>, Arc<Vec<CacheDefinition>>);

/// Definitions of the caches whose sockets this node binds, set with each proposal.
pub(crate) type ServedCaches = Rc<RefCell<Option<Arc<Vec<CacheDefinition>>>>>;

/// Reserved worker barrier and the control worker's prepared listeners.
struct Transition<'a> {
    guard: Option<crate::app::rollout::Guard<'a, WorkerId, Vec<CacheDefinition>>>,

    listeners: Option<PreparedListeners>,
}

impl CacheTransition for Transition<'_> {
    fn commit(mut self: Box<Self>) {
        if let Some(listeners) = self.listeners.take() {
            listeners.commit();
        }
        if let Some(guard) = self.guard.take() {
            guard.commit();
        }
    }
}

impl CachePublication {
    /// Propose changed definitions or reserve the acknowledged cut for atomic commit.
    #[cfg(any(test, feature = "dst"))]
    pub(crate) fn stage(
        &self,
        definitions: &[CacheDefinition],
    ) -> Result<Box<dyn CacheTransition + '_>> {
        self.stage_for(definitions, None)
    }

    /// Like [`Self::stage`], binding sockets only for the caches whose pool in
    /// `membership` has this node. A change of the served caches alone is a
    /// new proposal, so a node that leaves a pool unbinds its sockets.
    pub(crate) fn stage_for(
        &self,
        definitions: &[CacheDefinition],
        membership: Option<&crate::topology::Membership>,
    ) -> Result<Box<dyn CacheTransition + '_>> {
        racer_wire::control::validate_definitions(definitions)?;
        let served: Vec<CacheDefinition> = match (&self.local, membership) {
            (Some(local), Some(membership)) => definitions
                .iter()
                .filter(|definition| membership.serves(&definition.id, local))
                .cloned()
                .collect(),
            _ => definitions.to_vec(),
        };
        let mut proposal = self.proposal.borrow_mut();
        if proposal.as_ref().is_none_or(|(_, old, old_served)| {
            old.as_slice() != definitions || old_served.as_slice() != served
        }) {
            if definitions.len() > self.capacity {
                return Err(Error::Overloaded);
            }
            let value = Arc::new(definitions.to_vec());
            let served = Arc::new(served);
            *self.served.borrow_mut() = Some(served.clone());
            let generation = self.node.cache_rollout.propose(value.clone())?;
            self.listeners.borrow_mut().take();
            *proposal = Some((generation, value, served));
            return Err(Error::Unavailable);
        }
        let generation = proposal.as_ref().ok_or(Error::Internal)?.0;
        if self.node.cache_rollout.committed(generation)? {
            return Ok(Box::new(Transition {
                guard: None,
                listeners: None,
            }));
        }
        let guard = self.node.cache_rollout.stage(generation)?;
        let listeners = self
            .listeners
            .borrow_mut()
            .take()
            .ok_or(Error::Unavailable)?;
        if listeners.definitions() != served {
            return Err(Error::Unavailable);
        }
        Ok(Box::new(Transition {
            guard: Some(guard),
            listeners: Some(listeners),
        }))
    }
}

/// Whether this node keeps prefetch tickets of `cache`: the cache is
/// published and this node is in its pool.
fn prefetch_keeps(
    snapshot: &crate::control::Snapshot,
    local: &NodeId,
    cache: &racer_wire::control::CacheId,
) -> bool {
    snapshot.caches.contains(cache) && snapshot.membership.serves(cache, local)
}

impl WorkerApplication {
    /// Attach cache rollout policy only on the worker that owns control feeds.
    fn attach_cache_adapter(&self) {
        if let Some(control) = &self.control {
            control.attach_cache_publication(Rc::new(CachePublication {
                node: self.node.clone(),
                listeners: self.prepared_listeners.clone(),
                proposal: RefCell::new(None),
                local: Some(self.local.clone()),
                served: self.served_caches.clone(),
                capacity: self
                    .runtime
                    .admission
                    .policy()
                    .limits()
                    .metadata_entries
                    .get(),
            }));
        }
    }

    /// Prepare local resources and acknowledge only the current rollout generation.
    fn poll_cache_preparation(&mut self, cx: &mut Context<'_>) -> Result<()> {
        let node = self.node.clone();
        let Some(proposal) = node.cache_rollout.pending(&self.worker)? else {
            return Ok(());
        };
        let generation = proposal.generation;
        let definitions = proposal.value;
        if self.cache_preparing_generation != generation {
            self.cache_prepare_task.take();
            self.prepared_listeners.borrow_mut().take();
            self.cache_preparing_generation = generation;
        }
        // Reject publications exceeding this worker's metadata catalog.
        if definitions.len()
            > self
                .runtime
                .admission
                .policy()
                .limits()
                .metadata_entries
                .get()
        {
            return Ok(());
        }
        if self.control.is_some() && self.prepared_listeners.borrow().is_none() {
            if self.cache_prepare_task.is_none() {
                let clients = self.clients.clone();
                let prepared = self.prepared_listeners.clone();
                let startup = scope(&self.ctx().clock, self.timeout)?;
                // Bind only the caches whose pool has this node.
                let served = self
                    .served_caches
                    .borrow()
                    .clone()
                    .unwrap_or_else(|| definitions.clone());
                self.cache_prepare_task = Some(Box::pin(async move {
                    *prepared.borrow_mut() = Some(clients.prepare(&served, &startup).await?);
                    Ok(())
                }));
            }
            if let Some(result) = poll_task(&mut self.cache_prepare_task, cx) {
                match result {
                    Ok(()) => (),
                    Err(error) if transient(error) => (),
                    Err(error) => return Err(error),
                }
            }
            if self.prepared_listeners.borrow().is_none() {
                return Ok(());
            }
        }
        match node.cache_rollout.ack(self.worker, generation) {
            Ok(()) | Err(Error::StaleFlight) => (),
            Err(error) => return Err(error),
        }
        Ok(())
    }
}

/// Readiness expires unless every required worker keeps progressing.
#[derive(Default)]
struct Observations {
    pub health: Health,

    workers:
        Mutex<HashMap<WorkerId, (Resources, Option<racer_wire::control::PublicationSequence>)>>,
}

impl Observations {
    /// Record fixture readiness without an accepted publication cursor.
    #[cfg(test)]
    fn record(&self, worker: WorkerId, resources: Resources, count: usize) -> Result<()> {
        self.record_snapshot(
            worker,
            resources,
            count,
            None,
            racer_io::Clock::host().now(),
        )
    }

    /// Combine fresh worker observations into node-wide readiness.
    fn record_snapshot(
        &self,
        worker: WorkerId,
        resources: Resources,
        count: usize,
        sequence: Option<racer_wire::control::PublicationSequence>,
        now: std::time::Instant,
    ) -> Result<()> {
        let mut workers = self.workers.lock().map_err(|_| Error::Unavailable)?;
        workers.insert(worker, (resources, sequence));

        let complete = workers.len() == count;
        let all = |test: fn(&Resources) -> bool| {
            complete
                && workers
                    .values()
                    .all(|(r, _)| test(r) && r.observed_until.is_some_and(|until| now < until))
        };
        let resources = Resources {
            workers_usable: all(|r| r.workers_usable),
            storage_usable: all(|r| r.storage_usable),
            listeners_usable: all(|r| r.listeners_usable),
            membership_usable: all(|r| r.membership_usable),
            admission_usable: all(|r| r.admission_usable),
            credentials_valid_until: workers
                .values()
                .map(|(r, _)| r.credentials_valid_until)
                .min()
                .flatten(),
            observed_until: workers
                .values()
                .map(|(r, _)| r.observed_until)
                .min()
                .flatten(),
        };
        // Judge usability at the aggregation instant under the health lock. A
        // separate check and Ready transition re-reads the clock, so a peer's
        // observation expiring in between failed the transition and, through
        // observe_health, terminated the process with a bare Unavailable.
        self.health.settle(resources, now)?;
        Ok(())
    }

    /// Count fresh worker observations matching the accepted publication.
    fn membership_workers(
        &self,
        diagnostic: &mut crate::telemetry::MembershipDiagnostic,
        count: usize,
        now: std::time::Instant,
    ) -> Result<()> {
        let workers = self.workers.lock().map_err(|_| Error::Unavailable)?;

        diagnostic.expected_workers = count;
        diagnostic.matching_workers = workers
            .values()
            .filter(|(r, sequence)| {
                sequence.is_some_and(|s| s.0 == diagnostic.accepted_sequence)
                    && r.workers_usable
                    && r.observed_until.is_some_and(|until| now < until)
            })
            .count();
        Ok(())
    }
}

impl WorkerApplication {
    /// Start diagnostics on the control worker using its live publication observer.
    fn start_diagnostics(&mut self, cx: &mut Context<'_>) -> Result<()> {
        if self.control.is_none() {
            return Ok(());
        }
        let control = self.control.as_ref().unwrap().clone();
        let node = self.node.clone();
        let clock = self.ctx().clock.clone();
        self.telemetry
            .membership
            .set(Rc::new(move || {
                let mut diagnostic = control.membership_diagnostic()?;
                node.observations
                    .membership_workers(&mut diagnostic, node.count, clock.now())?;
                Ok(diagnostic)
            }))
            .map_err(|_| Error::InvalidConfiguration)?;
        self.telemetry
            .config
            .set(self.node.sizing.clone())
            .map_err(|_| Error::InvalidConfiguration)?;
        let node = self.node.clone();
        let device_directory = self.device_directory.clone();
        self.telemetry
            .hardware
            .set(Rc::new(move || -> crate::telemetry::HardwareJob {
                // Capture the small Racer view here; the helper thread walks sysfs.
                let context = Arc::clone(&node.hardware);
                let snapshot = node
                    .inventory
                    .snapshot()
                    .map_err(|error| format!("{error:?}"));
                let device_directory = device_directory.clone();
                Box::new(move |walk| {
                    crate::hardware::report_with_snapshot(
                        walk,
                        std::path::Path::new("/sys"),
                        &device_directory,
                        &context,
                        snapshot,
                    )
                })
            }))
            .map_err(|_| Error::InvalidConfiguration)?;
        self.telemetry
            .attach_io(self.runtime.reactor.clone(), self.runtime.admission.clone())?;
        let diagnostic_scope = untimed(&self.ctx().clock)?;
        let task_scope = diagnostic_scope.clone();
        let telemetry = self.telemetry.clone();
        let address = self.diagnostics_address;
        self.diagnostic_scope = Some(diagnostic_scope);
        self.diagnostic_task = Some(Box::pin(async move {
            telemetry.serve(address, &task_scope).await
        }));
        if let Some(result) = poll_task(&mut self.diagnostic_task, cx) {
            result?;
            return Err(Error::Unavailable);
        }
        Ok(())
    }

    /// Report this worker's current resources and credential lifetime.
    fn observe_health(&self) -> Result<()> {
        let node = &self.node;
        self.telemetry
            .metrics
            .observe_held(self.store.writer.index().held_snapshot());
        self.store.writer.observe_disks();
        self.store.writer.observe_cache_disks(&self.caches);
        self.telemetry
            .metrics
            .observe_retention(self.store.writer.retention().snapshot());
        let now = self.ctx().now();
        if self.control.is_some() {
            self.telemetry.metrics.set_gauge(
                crate::telemetry::Gauge::KeyringGeneration,
                self.keys.generation()?.unwrap_or(0),
            );
        }
        let credentials = self.keys.signing_identity().ok().and_then(|identity| {
            let expiry = identity.expires_at_seconds();
            if self.control.is_some() {
                self.telemetry
                    .metrics
                    .set_gauge(crate::telemetry::Gauge::IdentityExpiresAtSeconds, expiry);
            }
            let remaining = (UNIX_EPOCH + Duration::from_secs(expiry))
                .duration_since(self.ctx().clock.wall_now())
                .ok()?;
            now.checked_add(remaining)
        });
        let snapshot = self.snapshots.current().ok();
        node.observations.record_snapshot(
            self.worker,
            Resources {
                workers_usable: self.started && !self.stopping,
                storage_usable: self.store.writer.slabs().alignment().is_ok(),
                listeners_usable: self.started
                    && (self.control.is_none()
                        || self.peer_task.is_some() && self.diagnostic_task.is_some()),
                membership_usable: self.membership_usable(snapshot.as_deref()),
                admission_usable: !self.runtime.admission.is_stopped() && !self.stopping,
                credentials_valid_until: credentials,
                observed_until: Some(now + Duration::from_secs(2)),
            },
            node.count,
            self.snapshot_sequence,
            now,
        )
    }

    /// The worker applied `snapshot` and it lists this node. A node not
    /// listed in its own membership cannot route a read; a new node is
    /// listed only after it serves ("Joining members" in
    /// designs/racer-core-simulation.md), so it is not ready until then.
    fn membership_usable(&self, snapshot: Option<&Snapshot>) -> bool {
        snapshot.is_some_and(|s| {
            self.snapshot_sequence == Some(s.sequence)
                && s.membership.position(self.keys.node()).is_ok()
        })
    }

    /// Recover storage and accept initial control state before opening listeners.
    pub fn start<'a>(&'a mut self, startup: &'a RequestScope) -> Operation<'a, ()> {
        Box::pin(stoppable(async move {
            startup.check()?;
            if self.started || self.stopping {
                return Err(Error::InvalidConfiguration);
            }
            // The authenticated node identity was installed before this graph existed.
            self.keys.signing_identity()?;
            self.store
                .checkpoint
                .prepare_directory(&self.runtime.reactor, startup)
                .await?;
            let geometry = self.prepare_storage().await?;
            self.endpoint = Some(
                self.directory
                    .install(self.worker, self.coordinator.clone())?,
            );
            self.node.prepared.fetch_add(1, Ordering::Release);
            self.attach_cache_adapter();
            self.accept_initial_publication(startup).await?;
            self.wait_for_prepared_workers(startup).await?;
            // Recovery must consult the accepted cache UID set, not only secrets.
            self.recover_node(geometry, startup).await?;
            self.refresh_snapshot(startup)?;
            self.activate_native(startup).await?;
            self.start_listeners().await?;
            // Only now may managed control report this Pod: a primary
            // admits a new member once it reports, so peers never route to
            // a member whose listener is not open.
            if let Some(control) = &self.control {
                control.mark_serving(self.node.disk_capacity.load(Ordering::Acquire));
            }
            self.started = true;
            self.observe_health()?;
            Ok(())
        }))
    }

    /// Open storage and publish the effective disk capacity metrics.
    async fn prepare_storage(&self) -> Result<CheckpointGeometry> {
        let _ = self.store.open().await?;
        let geometry = self.store.checkpoint.geometry()?;
        let (payload, tail) = geometry.payload_capacity(
            self.store.eviction.reserve(),
            self.store.writer.index().page_capacity(),
        )?;
        self.telemetry
            .metrics
            .add_gauge(Gauge::EffectivePayloadBytes, payload);
        self.node
            .disk_capacity
            .fetch_add(payload, Ordering::Release);
        self.telemetry
            .metrics
            .add_gauge(Gauge::SegmentTailBytes, tail);
        self.telemetry.metrics.add_gauge(
            Gauge::DiskPageEntries,
            self.store.writer.index().page_capacity() as u64,
        );
        Ok(geometry)
    }

    /// Drive enrollment and local installation until the first publication is accepted.
    async fn accept_initial_publication(&mut self, startup: &RequestScope) -> Result<()> {
        if let Some(control) = self.control.clone() {
            let identity = start_control(&control, self.runtime.reactor.clone(), startup).await?;
            if identity.node() != self.keys.node() {
                return Err(Error::NodeIdentityChanged);
            }
            control.activate_identity()?;
            // Accept a complete compatible first snapshot before any listener.
            while self.snapshots.current().is_err() {
                startup.check()?;
                let turn = control_turn(startup, CONTROL_TURN)?;
                let mut progress = control.progress(&turn);
                let result = std::future::poll_fn(|cx| {
                    self.poll_keyring(cx)?;
                    self.poll_cache_preparation(cx)?;
                    let result = progress.as_mut().poll(cx).map(|r| r.map(|_| ()));
                    if matches!(result, Poll::Ready(Err(_))) {
                        return result;
                    }
                    // Progress can install the prepared first snapshot while
                    // awaiting the next long poll. Startup depends on that
                    // local commit, not on another controller publication.
                    startup.check()?;
                    if self.snapshots.current().is_ok() {
                        Poll::Ready(Ok(()))
                    } else {
                        result
                    }
                })
                .await;
                match result {
                    Ok(_) => (),
                    Err(error) if transient(error) => {
                        let io = ReactorControlIo::new(self.runtime.reactor.clone());
                        ReactorControlIo::sleep(
                            &io,
                            self.ctx().now() + Duration::from_millis(100),
                            startup,
                        )
                        .await?;
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(())
    }

    /// Keep rollout preparation moving until every registered worker is ready.
    async fn wait_for_prepared_workers(&mut self, startup: &RequestScope) -> Result<()> {
        let node = self.node.clone();
        std::future::poll_fn(|cx| {
            startup.check()?;
            self.poll_cache_preparation(cx)?;
            if stop_requested() {
                return Poll::Ready(Err(Error::Canceled));
            }
            if node.prepared.load(Ordering::Acquire) == node.count
                && self.snapshots.current().is_ok()
            {
                Poll::Ready(Ok(()))
            } else {
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        })
        .await
    }

    /// Start diagnostics and bind the control worker's peer listener before readiness.
    async fn start_listeners(&mut self) -> Result<()> {
        std::future::poll_fn(|cx| Poll::Ready(self.start_diagnostics(cx))).await?;
        self.task_scope = Some(untimed(&self.ctx().clock)?);
        if self.control.is_some() {
            let listener_scope = untimed(&self.ctx().clock)?;
            let peers = self.peers.clone();
            let peer_scope = listener_scope.clone();
            let address = self.peer_address;
            self.peer_task = Some(Box::pin(
                async move { peers.listen(address, &peer_scope).await },
            ));
            self.listener_scope = Some(listener_scope);
            // The first poll actually binds the socket. A failed bind is a
            // startup error, never a successful readiness transition.
            if let Some(result) =
                std::future::poll_fn(|cx| Poll::Ready(poll_task(&mut self.peer_task, cx))).await
            {
                result?;
                return Err(Error::Unavailable);
            }
        }
        Ok(())
    }
}

/// Divide node quotas and report the first resource that cannot fund worker progress.
fn partition_limits_with_cause(
    node: &Limits,
    workers: usize,
    rdma: bool,
) -> std::result::Result<Limits, (&'static str, Error)> {
    let invalid = |dimension| (dimension, Error::InvalidConfiguration);
    if workers == 0 {
        return Err(invalid("io_workers"));
    }
    let mut limits = node.clone();
    for (dimension, value) in [
        ("plaintext_bytes", &mut limits.plaintext_bytes),
        ("ciphertext_bytes", &mut limits.ciphertext_bytes),
        ("dirty_bytes", &mut limits.dirty_bytes),
        ("request_context_bytes", &mut limits.request_context_bytes),
        ("flights", &mut limits.flights),
        ("queue_entries", &mut limits.queue_entries),
        ("client_connections", &mut limits.client_connections),
        ("peer_connections", &mut limits.peer_connections),
        ("outbound_connections", &mut limits.outbound_connections),
        ("placement_cache_bytes", &mut limits.placement_cache_bytes),
        ("cached_paths", &mut limits.cached_paths),
        ("path_cache_bytes", &mut limits.path_cache_bytes),
        ("metadata_entries", &mut limits.metadata_entries),
        ("relay_transfers", &mut limits.relay_transfers),
    ] {
        *value = NonZeroUsize::new(value.get() / workers).ok_or_else(|| invalid(dimension))?;
    }
    // Registered memory is one node-wide pool owned by a single native thread;
    // it is never divided per worker.
    let floors = worker_floors(&limits, 1, false);
    let below = |value: NonZeroUsize, floor: u64| (value.get() as u64) < floor;
    for (dimension, insufficient) in [
        (
            "plaintext_bytes",
            below(limits.plaintext_bytes, floors.plaintext_bytes),
        ),
        (
            "ciphertext_bytes",
            below(limits.ciphertext_bytes, floors.ciphertext_bytes),
        ),
        ("dirty_bytes", below(limits.dirty_bytes, floors.dirty_bytes)),
        (
            "placement_cache_bytes",
            below(limits.placement_cache_bytes, floors.placement_cache_bytes),
        ),
        (
            "registered_bytes",
            rdma && native::buffer_count(&limits) == 0,
        ),
        (
            "request_context_bytes",
            below(limits.request_context_bytes, floors.request_context_bytes),
        ),
        // Diagnostics permanently partition the reactor and ControlProgress
        // quota. Preserve the ordinary two-slot progress floor alongside them.
        (
            "queue_entries",
            limits.queue_entries.get() < crate::telemetry::CONTROL_SLOTS + 2,
        ),
        (
            "outbound_connections",
            limits.outbound_connections < limits.connections_per_neighbor,
        ),
    ] {
        if insufficient {
            return Err(invalid(dimension));
        }
    }
    // Snapshot polling, renewal, and key delivery need independent control slots.
    let admission = flow_control::Quotas::new(AdmissionPolicy::new(limits.clone()));
    if admission.limit(crate::admission::ResourceClass::ControlConnection) < 3 {
        return Err(invalid("control_connections"));
    }
    Ok(limits)
}

/// Node-wide floors for `workers` I/O workers: each worker's progress floor
/// checked by [`partition_limits_with_cause`] (and, when `profiling`, by
/// [`size_workers_policy`]) times the worker count. The registered pool is
/// not divided, so its floor is one buffer for the whole node.
fn worker_floors(limits: &Limits, workers: u64, profiling: bool) -> crate::sizing::Floors {
    let page = crate::model::PAGE_BYTES;
    let window = limits.range_window_pages.get() as u64;
    let profiling_bytes = if profiling {
        crate::telemetry::primitives::server::BINARY_CONTROL_SLOTS
            * racer_io::scoped::SUBMISSION_BYTES
    } else {
        0
    };
    let request_context = crate::telemetry::RESERVED_BYTES
        + crate::peer::protocol::MIN_REQUEST_CONTEXT_BYTES
        + 4 * limits.header_bytes.get().max(crate::model::MAX_FIELD_BYTES)
        + profiling_bytes;
    let per_worker = |floor: u64| floor.saturating_mul(workers);
    crate::sizing::Floors {
        plaintext_bytes: per_worker((window + 1) * page),
        ciphertext_bytes: per_worker(crate::config::min_ciphertext_bytes(window)),
        dirty_bytes: per_worker(page + 16),
        request_context_bytes: per_worker(request_context as u64),
        placement_cache_bytes: per_worker(crate::topology::RANKING_BYTES as u64),
        path_cache_bytes: per_worker(1),
        registered_bytes: crate::rdma::BUFFER_LEN as u64,
        // A quarter of each worker's client share, up to three, is control.
        client_connections: per_worker(12),
        peer_connections: per_worker(1),
        outbound_connections: per_worker(limits.connections_per_neighbor.get() as u64),
    }
}

/// Report worker counts and CPU placement for one startup planning stage.
fn log_worker_plan(stage: &str, plan: &AffinityPlan) {
    let groups = plan.crypto_groups();
    eprintln!(
        "racer: stage=worker-plan state={stage} io_workers={} crypto_workers={} total_threads={} max_threads={}",
        plan.pairs.len(),
        groups.len(),
        plan.pairs.len() + groups.len(),
        plan.max_threads
    );
    for indices in groups {
        let crypto = &plan.pairs[indices[0]].crypto;
        let io = indices
            .iter()
            .map(|&index| {
                let pair = &plan.pairs[index];
                (pair.worker.0, pair.io.cpu, pair.io.numa_node)
            })
            .collect::<Vec<_>>();
        eprintln!(
            "racer: stage=worker-placement state={stage} crypto_cpu={} crypto_numa={:?} io_worker_cpu_numa={io:?}",
            crypto.cpu, crypto.numa_node
        );
    }
}

/// Reduce worker count until each shard can fund its required progress resources.
#[cfg(test)]
fn size_workers(node: &Limits, plan: &mut AffinityPlan, rdma: bool) -> Result<Limits> {
    size_workers_configured(node, plan, rdma, false)
}

#[cfg(test)]
fn size_workers_configured(
    node: &Limits,
    plan: &mut AffinityPlan,
    rdma: bool,
    profiling: bool,
) -> Result<Limits> {
    size_workers_policy(node, plan, rdma, profiling, false)
}

fn size_workers_policy(
    node: &Limits,
    plan: &mut AffinityPlan,
    rdma: bool,
    profiling: bool,
    exact: bool,
) -> Result<Limits> {
    // Reduce shards to fund progress, then rebalance shared crypto execution.
    let mut count = plan.pairs.len();
    // Shedding a few lanes to fund progress is reasonable; shedding most of them
    // silently converts a larger host into a smaller dataplane. Past this floor
    // the configuration is wrong and must say so instead of quietly complying.
    let floor = plan.pairs.len().div_ceil(2).max(1);
    let mut limiting_resource = None;
    loop {
        let partition = partition_limits_with_cause(node, count, rdma).and_then(|limits| {
            if profiling {
                if (limits.request_context_bytes.get() as u64)
                    < worker_floors(&limits, 1, true).request_context_bytes
                {
                    return Err(("pprof_context_bytes", Error::InvalidConfiguration));
                }
                if limits.queue_entries.get()
                    < crate::telemetry::CONTROL_SLOTS
                        + crate::telemetry::primitives::server::BINARY_CONTROL_SLOTS
                        + 2
                {
                    return Err(("pprof_queue_entries", Error::InvalidConfiguration));
                }
            }
            Ok(limits)
        });
        match partition {
            Ok(limits) => {
                if count != plan.pairs.len() {
                    eprintln!(
                        "racer: stage=worker-sizing planned_io={} final_io={count} limiting_resource={}",
                        plan.pairs.len(),
                        limiting_resource.unwrap_or("unknown")
                    );
                    plan.reduce_workers(count);
                }
                return Ok(limits);
            }
            Err((dimension, _)) if count > floor && !exact => {
                limiting_resource = Some(dimension);
                count -= 1;
            }
            Err((dimension, error)) => {
                eprintln!(
                    "racer: stage=worker-sizing io_workers={count} limiting_resource={dimension} error={error:?}"
                );
                return Err(error);
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;

#[cfg(test)]
mod lifecycle_policy_tests {
    //! Listener completion and control retry classification remain independent.

    use super::*;

    #[test]
    fn enrollment_retries_past_attempt_deadline_until_success() {
        let attempts = std::cell::Cell::new(0u32);
        let result = retry_enrollment(
            || {
                attempts.set(attempts.get() + 1);
                // Each attempt runs under its own deadline that expires first.
                let attempt = scope(&racer_io::Clock::host(), Duration::from_millis(1))?;
                std::thread::sleep(Duration::from_millis(2));
                if attempts.get() < 4 {
                    attempt.check()?;
                    unreachable!("attempt deadline elapsed");
                }
                Ok(7)
            },
            || false,
            Duration::ZERO,
        );
        assert_eq!(result, Ok(7));
        assert_eq!(attempts.get(), 4);
        // Transient control unavailability is also retried.
        let seen = std::cell::Cell::new(0);
        let result = retry_enrollment(
            || {
                seen.set(seen.get() + 1);
                match seen.get() {
                    1 => Err(Error::Unavailable),
                    2 => Err(Error::Overloaded),
                    3 => Err(Error::Io),
                    _ => Ok(()),
                }
            },
            || false,
            Duration::ZERO,
        );
        assert_eq!((result, seen.get()), (Ok(()), 4));
    }

    #[test]
    fn control_turns_are_bounded_and_never_outlive_startup() {
        // Managed startup is untimed and ends only when stopped.
        let long = RequestScope::untimed(RequestId([0; 16]), racer_io::Clock::host()).unwrap();
        assert_eq!(long.deadline_at(), None);
        let turn = control_turn(&long, CONTROL_TURN).unwrap();
        let now = racer_io::Clock::host().now();
        assert!(turn.deadline.0 <= now + CONTROL_TURN);
        assert!(turn.deadline.0 > now + racer_wire::control::POLL_WAIT);
        // Expiry of a turn must not cancel startup.
        let _ = turn.cancel();
        assert_eq!(long.check(), Ok(()));
        let short = scope(&racer_io::Clock::host(), Duration::from_millis(5)).unwrap();
        let turn = control_turn(&short, CONTROL_TURN).unwrap();
        assert_eq!(turn.deadline.0, short.deadline.0);
    }

    #[test]
    fn stoppable_startup_ends_promptly_and_passes_results() {
        use std::sync::atomic::AtomicBool;
        let stop = AtomicBool::new(false);
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        let mut pending = Box::pin(stoppable_by(
            || stop.load(Ordering::Relaxed),
            std::future::pending::<Result<()>>(),
        ));
        assert!(pending.as_mut().poll(&mut cx).is_pending());
        stop.store(true, Ordering::Relaxed);
        assert_eq!(
            pending.as_mut().poll(&mut cx),
            Poll::Ready(Err(Error::Canceled))
        );
        let clear = AtomicBool::new(false);
        let mut done = Box::pin(stoppable_by(|| clear.load(Ordering::Relaxed), async {
            Err::<(), _>(Error::Unauthorized)
        }));
        assert_eq!(
            done.as_mut().poll(&mut cx),
            Poll::Ready(Err(Error::Unauthorized))
        );
    }

    #[test]
    fn enrollment_permanent_errors_are_not_retried() {
        for permanent in [
            Error::NodeIdentityChanged,
            Error::Unauthorized,
            Error::InvalidConfiguration,
            Error::Internal,
        ] {
            let calls = std::cell::Cell::new(0);
            let result: Result<()> = retry_enrollment(
                || {
                    calls.set(calls.get() + 1);
                    Err(permanent)
                },
                || false,
                Duration::ZERO,
            );
            assert_eq!((result, calls.get()), (Err(permanent), 1));
        }
    }

    #[test]
    fn enrollment_stop_is_prompt() {
        // Stop before any attempt.
        let result: Result<()> = retry_enrollment(|| unreachable!(), || true, Duration::ZERO);
        // Only a signal-requested cancellation is a clean stop; other errors stay fatal.
        assert!(signal_stop(result.unwrap_err(), true));
        assert!(!signal_stop(Error::Canceled, false));
        assert!(!signal_stop(Error::Unavailable, true));
        assert_eq!(result, Err(Error::Canceled));
        // Stop during a long pace is observed within a short slice.
        let begun = std::time::Instant::now();
        let calls = std::cell::Cell::new(0);
        let result: Result<()> = retry_enrollment(
            || {
                calls.set(calls.get() + 1);
                Err(Error::DeadlineExceeded)
            },
            || begun.elapsed() > Duration::from_millis(100),
            Duration::from_secs(3600),
        );
        assert_eq!((result, calls.get()), (Err(Error::Canceled), 1));
        assert!(begun.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn enrollment_budget_is_independent_of_request_timeout() {
        let config = Config::from_lookup(|name| {
            Ok(match name {
                "RACER_CLUSTER_ID" => Some("00000000-0000-4000-8000-000000000001".into()),
                "RACER_CONTROL_ENDPOINT" => Some("https://control.example".into()),
                "RACER_REQUEST_TIMEOUT_MS" => Some("1".into()),
                "RACER_READER_STALL_TIMEOUT_MS" => Some("1".into()),
                "RACER_ENABLE_RDMA" => Some("false".into()),
                _ => None,
            })
        });
        assert_eq!(
            config.expect("config").request_timeout,
            Duration::from_millis(1)
        );
        assert!(MANAGED_ENROLLMENT_ATTEMPT >= Duration::from_secs(60));
        assert!(MANAGED_ENROLLMENT_PACE > Duration::ZERO);
    }

    #[test]
    fn exact_sizing_rejects_unfunded_workers_without_reduction() {
        let mut config = Config::from_lookup(|name| {
            Ok(match name {
                "RACER_CLUSTER_ID" => Some("00000000-0000-4000-8000-000000000001".into()),
                "RACER_CONTROL_ENDPOINT" => Some("https://control.example".into()),
                "RACER_ENABLE_RDMA" => Some("false".into()),
                _ => None,
            })
        })
        .unwrap();
        config.io_workers = Some(20);
        config.crypto_helpers = Some(20);
        config.max_threads = 40;
        let mut plan = AffinityPlan::from_topology(
            &config,
            crate::affinity::EffectiveTopology {
                cpus: (0..72)
                    .map(|cpu| crate::affinity::CpuLocation {
                        cpu,
                        package: 0,
                        core: cpu,
                        numa_node: Some(0),
                    })
                    .collect(),
                quota: None,
                nics: vec![],
            },
            &[],
        )
        .unwrap();
        let mut limits = config.limits.clone();
        limits.queue_entries = NonZeroUsize::new(1).unwrap();
        assert!(size_workers_policy(&limits, &mut plan, false, false, true).is_err());
        assert_eq!(plan.pairs.len(), 20);
        assert_eq!(plan.crypto_groups().len(), 20);
        for (index, pair) in plan.pairs.iter().enumerate() {
            assert_eq!(pair.io.cpu, index);
            assert_eq!(pair.crypto.cpu, 20 + index);
        }
    }

    #[test]
    fn exact_helper_counts_preserve_successful_per_io_budgets() {
        let make = |helpers: usize| {
            let config = Config::from_lookup(|name| {
                Ok(match name {
                    "RACER_CLUSTER_ID" => Some("00000000-0000-4000-8000-000000000001".into()),
                    "RACER_CONTROL_ENDPOINT" => Some("https://control.example".into()),
                    "RACER_ENABLE_RDMA" => Some("false".into()),
                    "RACER_IO_WORKERS" => Some("20".into()),
                    "RACER_CRYPTO_HELPERS" => Some(helpers.to_string()),
                    "RACER_MAX_THREADS" => Some((20 + helpers).to_string()),
                    "RACER_PLAINTEXT_BYTES" => Some("4294967296".into()),
                    "RACER_CIPHERTEXT_BYTES" => Some("8589934592".into()),
                    "RACER_DIRTY_BYTES" => Some("1073741824".into()),
                    // Each worker funds the 1 MiB diagnostic response buffers.
                    "RACER_REQUEST_CONTEXT_BYTES" => Some("536870912".into()),
                    "RACER_QUEUE_ENTRIES"
                    | "RACER_CLIENT_CONNECTIONS"
                    | "RACER_OUTBOUND_CONNECTIONS" => Some("1024".into()),
                    "RACER_RELAY_TRANSFERS" => Some("64".into()),
                    _ => None,
                })
            })
            .unwrap();
            let mut plan = AffinityPlan::from_topology(
                &config,
                crate::affinity::EffectiveTopology {
                    cpus: (0..144)
                        .map(|cpu| crate::affinity::CpuLocation {
                            cpu,
                            package: 0,
                            core: cpu,
                            numa_node: Some(cpu / 72),
                        })
                        .collect(),
                    quota: None,
                    nics: vec![],
                },
                &[],
            )
            .unwrap();
            let limits = size_workers_policy(&config.limits, &mut plan, false, true, true).unwrap();
            assert_eq!(plan.pairs.len(), 20);
            assert_eq!(plan.crypto_groups().len(), helpers);
            assert_eq!(limits.plaintext_bytes.get(), 4294967296 / 20);
            assert_eq!(limits.ciphertext_bytes.get(), 8589934592 / 20);
            (
                format!("{limits:?}"),
                config.admission_history_per_worker(20).unwrap(),
            )
        };
        assert_eq!(make(10), make(20));
    }

    #[test]
    fn profiling_worker_sizing_preserves_memory_and_ordinary_slots() {
        let mut config = Config::from_lookup(|name| {
            Ok(match name {
                "RACER_CLUSTER_ID" => Some("00000000-0000-4000-8000-000000000001".into()),
                "RACER_CONTROL_ENDPOINT" => Some("https://control.example".into()),
                "RACER_ENABLE_RDMA" => Some("false".into()),
                "RACER_PPROF_ENABLED" => Some("true".into()),
                _ => None,
            })
        })
        .unwrap();
        let mut plan = AffinityPlan::from_topology(
            &config,
            crate::affinity::EffectiveTopology {
                cpus: (0..16)
                    .map(|cpu| crate::affinity::CpuLocation {
                        cpu,
                        package: 0,
                        core: cpu,
                        numa_node: Some(0),
                    })
                    .collect(),
                quota: None,
                nics: vec![],
            },
            &[],
        )
        .unwrap();
        let mut ordinary_plan = AffinityPlan {
            pairs: plan.pairs.clone(),
            max_threads: plan.max_threads,
            owner_cpu: None,
        };
        config.scale_limits(plan.pairs.len()).unwrap();
        let limits = size_workers_configured(&config.limits, &mut plan, false, true).unwrap();
        size_workers_configured(&config.limits, &mut ordinary_plan, false, false).unwrap();
        assert_eq!(plan.pairs.len(), ordinary_plan.pairs.len());
        assert!(
            plan.pairs.len() > 3,
            "profiling must not impose a 16MiB per-worker floor"
        );
        assert!(
            limits.queue_entries.get()
                >= crate::telemetry::CONTROL_SLOTS
                    + crate::telemetry::primitives::server::BINARY_CONTROL_SLOTS
                    + 2
        );
        let mut small = config.limits.clone();
        small.queue_entries = NonZeroUsize::new(8).unwrap();
        assert!(size_workers_configured(&small, &mut plan, false, true).is_err());
        small.queue_entries = config.limits.queue_entries;
        small.request_context_bytes = NonZeroUsize::new(crate::telemetry::RESERVED_BYTES).unwrap();
        assert!(size_workers_configured(&small, &mut plan, false, true).is_err());
    }

    #[test]
    fn profiling_preserves_ten_io_five_crypto_benchmark_plan() {
        let mut config = Config::from_lookup(|name| {
            Ok(match name {
                "RACER_CLUSTER_ID" => Some("00000000-0000-4000-8000-000000000001".into()),
                "RACER_CONTROL_ENDPOINT" => Some("https://control.example".into()),
                "RACER_ENABLE_RDMA" => Some("false".into()),
                "RACER_MAX_THREADS" => Some("15".into()),
                "RACER_PLAINTEXT_BYTES" | "RACER_CIPHERTEXT_BYTES" => Some("8589934592".into()),
                "RACER_DIRTY_BYTES" => Some("1073741824".into()),
                "RACER_REQUEST_CONTEXT_BYTES" => Some("268435456".into()),
                _ => None,
            })
        })
        .unwrap();
        let mut enabled = AffinityPlan::from_topology(
            &config,
            crate::affinity::EffectiveTopology {
                cpus: (0..15)
                    .map(|cpu| crate::affinity::CpuLocation {
                        cpu,
                        core: cpu,
                        package: 0,
                        numa_node: Some(0),
                    })
                    .collect(),
                quota: None,
                nics: vec![],
            },
            &[],
        )
        .unwrap();
        let mut disabled = AffinityPlan {
            pairs: enabled.pairs.clone(),
            max_threads: enabled.max_threads,
            owner_cpu: None,
        };
        config.scale_limits(enabled.pairs.len()).unwrap();
        size_workers_configured(&config.limits, &mut enabled, false, true).unwrap();
        size_workers_configured(&config.limits, &mut disabled, false, false).unwrap();
        assert_eq!(enabled.pairs.len(), 10);
        assert_eq!(enabled.crypto_groups().len(), 5);
        assert_eq!(enabled.pairs.len(), disabled.pairs.len());
        assert_eq!(
            enabled.crypto_groups().len(),
            disabled.crypto_groups().len()
        );
    }

    /// Only cancellation and deadline expiry become successful shutdown outcomes.
    #[test]
    fn listener_completion_preserves_serving_and_shutdown_errors() {
        for result in [
            Ok(()),
            Err(Error::Canceled),
            Err(Error::DeadlineExceeded),
            Err(Error::Io),
            Err(Error::Unavailable),
            Err(Error::Overloaded),
            Err(Error::Unauthorized),
            Err(Error::Os(libc::EIO)),
        ] {
            assert_eq!(
                listener_completion(result, false, WorkerId(0), "test"),
                result.and(Err(Error::Unavailable)),
            );
            let expected = match result {
                Ok(()) | Err(Error::Canceled | Error::DeadlineExceeded) => Ok(()),
                other => other,
            };
            assert_eq!(
                listener_completion(result, true, WorkerId(0), "test"),
                expected
            );
        }
    }

    /// A pending listener is retained without invoking completion policy.
    #[test]
    fn pending_listener_is_not_a_completion() {
        let mut task: Option<Operation<'static, ()>> = Some(Box::pin(std::future::pending()));
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert!(poll_task(&mut task, &mut cx).is_none());
        assert!(task.is_some());
    }
}

/// Bound the per-cache origin pool by outbound admission so the pool's
/// metadata reservation engages before page fetches hold every outbound slot.
pub(crate) fn origin_pool_capacity(configured: usize, outbound: usize) -> usize {
    configured.min(outbound).max(1)
}

/// Per-worker memory-pressure state. Every worker applies the shared level;
/// only the sampling worker owns the cgroup monitor and trims the allocator.
struct WorkerPressure {
    /// None when `RACER_MEMORY_PRESSURE=false`.
    shared: Option<crate::pressure::SharedPressure>,
    responder: crate::pressure::PressureResponder,
    monitor: Option<crate::pressure::PressureMonitor>,
    trims: crate::pressure::TrimSchedule,
    /// Whether this worker publishes process memory telemetry.
    samples_memory: bool,
    next_memory_sample: std::time::Instant,
}

impl WorkerPressure {
    fn new(
        enabled: bool,
        shared: &crate::pressure::SharedPressure,
        sampler: bool,
        now: std::time::Instant,
    ) -> Self {
        Self {
            shared: enabled.then(|| shared.clone()),
            responder: Default::default(),
            monitor: (enabled && sampler)
                .then(|| crate::pressure::PressureMonitor::new(shared.clone())),
            trims: Default::default(),
            samples_memory: sampler,
            next_memory_sample: now,
        }
    }
}

/// Resolve `RACER_ENABLE_GPU` into the process GPU slot. `built` says
/// whether the binary has the `cuda` feature; `loader` loads the driver.
///
/// - `false`: off; nothing GPU-related runs.
/// - `true`: an explicit request. Start the helper now and fail startup when
///   no GPU is usable.
/// - `auto` with `cuda`: touch no GPU now. The helper (driver load, cuInit,
///   contexts, decrypt probe, cuFile open) starts on the first `gpu-read`
///   request head, once per process; if that start fails or finds no usable
///   GPU, GPU mode stays off (501) and is never retried.
/// - `auto` without `cuda`: off, logged as `reason=not-built`.
///
/// Once a helper exists, metrics report it and, with RDMA on (`links`),
/// peers' NICs may write `gpu-read` pages into GPU landing buffers
/// (GPUDirect RDMA): activation registers them per rail, and rails already
/// active when a lazy start finishes get them on the owner worker's next
/// turn.
pub(crate) fn gpu_slot(
    config: &Config,
    built: bool,
    telemetry: Arc<crate::gpu_telemetry::GpuTelemetry>,
    links: Option<Arc<crate::rdma::LinkNode>>,
    loader: crate::gpu::Loader,
) -> Result<Arc<crate::gpu_slot::GpuSlot>> {
    use crate::config::GpuMode;
    let landing_bytes = config.gpu_landing_bytes;
    let on_start = move |gpu: &Arc<crate::gpu::GpuHelper>| {
        telemetry.attach_helper(gpu.clone());
        if let Some(links) = links {
            links.set_gpu_landing(gpu.clone(), landing_bytes);
            telemetry.attach_landing(links.gpu_landing().clone());
        }
    };
    let mode = config.enable_gpu;
    let options = crate::gpu::GpuOptions {
        staging_bytes: config.gpu_staging_bytes,
        pci_p2pdma: crate::gpu::pci_p2pdma(config.gpu_pci_p2pdma, &config.device_directory),
        peer: config.gpu_peer,
        ..crate::gpu::GpuOptions::default()
    };
    if mode == GpuMode::Auto && built {
        eprintln!("racer: stage=gpu state=standby start=first-gpu-read");
        return Ok(Arc::new(crate::gpu_slot::GpuSlot::lazy(
            Box::new(move || crate::gpu::GpuHelper::start_built(mode, built, options, loader)),
            Box::new(on_start),
        )));
    }
    let gpu = crate::gpu::GpuHelper::start_built(mode, built, options, loader)?;
    if let Some(gpu) = &gpu {
        on_start(gpu);
    }
    Ok(Arc::new(crate::gpu_slot::GpuSlot::ready(gpu)))
}
