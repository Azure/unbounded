//! GPU helper: a coordinator thread and one executor thread per GPU.
//!
//! The coordinator (`racer-gpu`) loads the CUDA driver, discovers GPUs and
//! imports client allocations; each GPU's executor (`racer-gpu-N`) adopts and
//! releases those imports and answers on a one-shot channel. I/O threads never
//! block on CUDA.
//!
//! Each executor accepts a bounded number of new imports: at most
//! `queue_depth` messages ([`QUEUE_DEPTH`] by default) may wait for one GPU
//! before an import is refused with [`Error::Overloaded`]. A release is
//! always accepted and waits behind messages already queued, so it is handled
//! after its import is adopted.
//!
//! `racer_gpu` leaks and counts anything whose release fails, so memory a GPU
//! may still write is never freed. When the helper is dropped, the executors
//! finish and answer every queued message before they exit.

use crate::config::GpuMode;
use crate::error::Error;
use crate::error::Result;
use crossbeam_channel::{Receiver, Sender};
use futures::channel::oneshot;
use racer_gpu::DeviceInfo;
use std::collections::HashMap;
use std::ops::Range;
use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// New imports each GPU executor accepts before the coordinator gets
/// [`Error::Overloaded`].
pub const QUEUE_DEPTH: usize = 128;

/// Builds the GPU backend on the coordinator thread.
pub type Loader = Box<dyn FnOnce() -> racer_gpu::Result<racer_gpu::Gpu> + Send>;

/// Counters for the GPU helper, for logs and tests.
#[derive(Debug, Default)]
pub struct GpuCounters {
    /// Messages refused because their GPU's executor queue was full.
    pub queue_full: AtomicU64,
}

/// Startup options for [`GpuHelper`].
#[derive(Clone, Copy, Debug)]
pub struct GpuOptions {
    /// New imports each GPU executor accepts before [`Error::Overloaded`].
    /// See [`QUEUE_DEPTH`].
    pub queue_depth: usize,
}

impl Default for GpuOptions {
    fn default() -> Self {
        Self {
            queue_depth: QUEUE_DEPTH,
        }
    }
}

/// Per-GPU state shared with I/O threads.
struct DeviceShared {
    ordinal: i32,
    queue: Arc<Queue>,
}

/// A message to the coordinator thread.
enum Job {
    Import {
        id: u64,
        fd: OwnedFd,
        allocation_size: u64,
        window: Range<u64>,
        gpu_uuid: Option<[u8; 16]>,
        reply: oneshot::Sender<Result<i32>>,
    },
    Release {
        id: u64,
        reply: Option<oneshot::Sender<Result<()>>>,
    },
    #[cfg(test)]
    Run(Box<dyn FnOnce() + Send>),
}

/// A message to a GPU executor.
enum Task {
    Adopt {
        id: u64,
        import: Arc<racer_gpu::ImportedAllocation>,
    },
    Release {
        id: u64,
        reply: Option<oneshot::Sender<Result<()>>>,
    },
}

/// A GPU executor's inbox, built from crossbeam channels. Control messages
/// are unbounded so a release is never refused, but a new import is refused
/// once `depth` messages are already queued.
struct Queue {
    control: Sender<Task>,
    control_rx: Receiver<Task>,
    wake: Sender<()>,
    wake_rx: Receiver<()>,
    depth: usize,
    closed: AtomicBool,
}

impl Queue {
    fn new(depth: usize) -> Self {
        let (control, control_rx) = crossbeam_channel::unbounded();
        let (wake, wake_rx) = crossbeam_channel::bounded(1);
        Self {
            control,
            control_rx,
            wake,
            wake_rx,
            depth: depth.max(1),
            closed: AtomicBool::new(false),
        }
    }

    /// Wake the executor to check its queue. A pending wake already makes the
    /// executor run, so this never blocks.
    fn wake(&self) {
        let _ = self.wake.try_send(());
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Queue a control message. A new import gets [`Error::Overloaded`] when
    /// `depth` messages are already queued; a release is always accepted.
    /// Both get [`Error::Unavailable`] once closed.
    fn control(&self, task: Task) -> Result<()> {
        if self.is_closed() {
            return Err(Error::Unavailable);
        }
        if matches!(&task, Task::Adopt { .. }) && self.queued() >= self.depth {
            return Err(Error::Overloaded);
        }
        self.control.send(task).map_err(|_| Error::Unavailable)?;
        self.wake();
        Ok(())
    }

    /// Messages queued for this executor now.
    fn queued(&self) -> usize {
        self.control.len()
    }

    /// Take queued messages. With nothing queued, wait for one: up to `wait`,
    /// or until one arrives or the queue closes when `wait` is `None`. Also
    /// returns whether the queue is closed.
    fn take(&self, wait: Option<std::time::Duration>) -> (Vec<Task>, bool) {
        let mut select = crossbeam_channel::Select::new();
        let control = select.recv(&self.control_rx);
        let wake = select.recv(&self.wake_rx);
        let selected = match wait {
            Some(wait) => select.select_timeout(wait).ok(),
            None => Some(select.select()),
        };
        let mut control_task = None;
        if let Some(operation) = selected {
            match operation.index() {
                index if index == control => {
                    control_task = operation.recv(&self.control_rx).ok();
                }
                index if index == wake => {
                    let _ = operation.recv(&self.wake_rx);
                }
                _ => {}
            }
        }
        let mut tasks = Vec::new();
        if let Some(task) = control_task {
            tasks.push(task);
        }
        while let Ok(task) = self.control_rx.try_recv() {
            tasks.push(task);
        }
        (tasks, self.is_closed())
    }

    /// Refuse new messages; the executor drains what is queued and exits.
    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.wake();
    }
}

/// Handle to the GPU threads. Shared by every worker.
pub struct GpuHelper {
    jobs: Sender<Job>,
    devices: Vec<DeviceInfo>,
    next: AtomicU64,
    leaked: Arc<AtomicU64>,
    shared: Arc<Vec<DeviceShared>>,
    counters: Arc<GpuCounters>,
    owners: Arc<Mutex<HashMap<u64, i32>>>,
}

impl GpuHelper {
    /// Resolve `mode` against hardware. Returns `None` when GPU mode is off.
    pub fn start(mode: GpuMode, options: GpuOptions) -> Result<Option<Arc<Self>>> {
        Self::start_built(
            mode,
            cfg!(feature = "cuda"),
            options,
            Box::new(racer_gpu::Gpu::load),
        )
    }

    /// [`Self::start`] with `built` standing in for the `cuda` feature and a
    /// custom backend loader. `loader` is not called when GPU mode is off.
    pub fn start_built(
        mode: GpuMode,
        built: bool,
        options: GpuOptions,
        loader: Loader,
    ) -> Result<Option<Arc<Self>>> {
        match mode {
            GpuMode::Disabled => Ok(None),
            GpuMode::Auto if !built => {
                eprintln!("racer: stage=gpu state=disabled reason=not-built");
                Ok(None)
            }
            _ => Self::start_with_options(mode, options, loader),
        }
    }

    /// Start the helper with a custom backend loader and default options.
    pub fn start_with(mode: GpuMode, loader: Loader) -> Result<Option<Arc<Self>>> {
        Self::start_with_options(mode, GpuOptions::default(), loader)
    }

    /// Start the helper with a custom backend loader and options.
    pub fn start_with_options(
        mode: GpuMode,
        options: GpuOptions,
        loader: Loader,
    ) -> Result<Option<Arc<Self>>> {
        if mode == GpuMode::Disabled {
            return Ok(None);
        }
        let (jobs, receiver) = crossbeam_channel::unbounded();
        let (ready, started) = crossbeam_channel::bounded(1);
        let leaked = Arc::new(AtomicU64::new(0));
        let counters = Arc::new(GpuCounters::default());
        let owners = Arc::new(Mutex::new(HashMap::new()));
        let state = HelperState {
            leaked: leaked.clone(),
            counters: counters.clone(),
            queue_depth: options.queue_depth.max(1),
            owners: owners.clone(),
        };
        std::thread::Builder::new()
            .name("racer-gpu".into())
            .spawn(move || coordinator_main(loader, receiver, ready, state))
            .map_err(|_| Error::Unavailable)?;
        let found = started.recv().map_err(|_| Error::Unavailable)?;
        let (devices, queues) = match found {
            Ok((devices, queues)) if !devices.is_empty() => (devices, queues),
            outcome => {
                let reason = match outcome {
                    Err(error) => error.to_string(),
                    Ok(_) => "no-usable-gpu".into(),
                };
                eprintln!("racer: stage=gpu state=disabled reason={reason}");
                return if mode == GpuMode::Required {
                    Err(Error::Unavailable)
                } else {
                    Ok(None)
                };
            }
        };
        let shared = devices
            .iter()
            .zip(queues)
            .map(|(device, queue)| DeviceShared {
                ordinal: device.ordinal,
                queue,
            })
            .collect::<Vec<_>>();
        eprintln!(
            "racer: stage=gpu state=enabled usable={} queue_depth={}",
            devices.len(),
            options.queue_depth.max(1),
        );
        Ok(Some(Arc::new(Self {
            jobs,
            devices,
            next: AtomicU64::new(1),
            leaked,
            shared: Arc::new(shared),
            counters,
            owners,
        })))
    }

    /// GPU counters.
    pub fn counters(&self) -> &GpuCounters {
        &self.counters
    }

    fn device(&self, ordinal: i32) -> Option<&DeviceShared> {
        self.shared.iter().find(|device| device.ordinal == ordinal)
    }

    /// Control messages queued on GPU `ordinal`'s executor.
    pub fn queued(&self, ordinal: i32) -> usize {
        self.device(ordinal)
            .map_or(0, |device| device.queue.queued())
    }

    /// Usable GPUs found at startup.
    pub fn devices(&self) -> &[DeviceInfo] {
        &self.devices
    }

    /// GPU resources leaked on purpose after a failed release.
    pub fn leaked(&self) -> u64 {
        self.leaked.load(Ordering::Relaxed)
    }

    /// Imported allocations the helper currently holds.
    pub fn open_requests(&self) -> usize {
        self.owners.lock().map_or(0, |owners| owners.len())
    }

    /// Import a client allocation on the GPU that owns it. Returns the new
    /// request id and the executor's answer with the GPU ordinal.
    pub fn import(
        &self,
        fd: OwnedFd,
        allocation_size: u64,
        window: Range<u64>,
        gpu_uuid: Option<[u8; 16]>,
    ) -> Result<(u64, oneshot::Receiver<Result<i32>>)> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (reply, answer) = oneshot::channel();
        self.send(Job::Import {
            id,
            fd,
            allocation_size,
            window,
            gpu_uuid,
            reply,
        })?;
        Ok((id, answer))
    }

    fn send(&self, job: Job) -> Result<()> {
        self.jobs.send(job).map_err(|_| Error::Unavailable)
    }

    fn note_queue_full(&self) {
        self.counters.queue_full.fetch_add(1, Ordering::Relaxed);
    }

    /// Release request `id`: on its executor, behind its work, or through the
    /// coordinator when its import has not answered yet.
    pub fn release(&self, id: u64, reply: Option<oneshot::Sender<Result<()>>>) -> Result<()> {
        let owner = self
            .owners
            .lock()
            .ok()
            .and_then(|owners| owners.get(&id).copied());
        match owner.and_then(|ordinal| self.device(ordinal)) {
            Some(device) => {
                let result = device.queue.control(Task::Release { id, reply });
                if result == Err(Error::Overloaded) {
                    self.note_queue_full();
                }
                result
            }
            None => self.send(Job::Release { id, reply }),
        }
    }

    /// Run `f` on the coordinator thread and wait for it. Tests use this to
    /// reach thread-local simulation state.
    #[cfg(test)]
    pub(crate) fn run<R: Send + 'static>(&self, f: impl FnOnce() -> R + Send + 'static) -> R {
        let (tx, rx) = std::sync::mpsc::channel();
        self.send(Job::Run(Box::new(move || {
            let _ = tx.send(f());
        })))
        .unwrap();
        rx.recv().unwrap()
    }
}

/// Shared handles the GPU threads start with.
struct HelperState {
    leaked: Arc<AtomicU64>,
    counters: Arc<GpuCounters>,
    queue_depth: usize,
    owners: Arc<Mutex<HashMap<u64, i32>>>,
}

/// One GPU, shared by the coordinator and its executor.
struct Device {
    ordinal: i32,
    context: racer_gpu::Context,
    queue: Arc<Queue>,
}

/// GPU state the coordinator and the executors share.
struct Engine {
    gpu: racer_gpu::Gpu,
    devices: Vec<Arc<Device>>,
    state: HelperState,
}

impl Engine {
    fn device(&self, ordinal: i32) -> Result<&Arc<Device>> {
        self.devices
            .iter()
            .find(|device| device.ordinal == ordinal)
            .ok_or(Error::Internal)
    }

    fn note_leaks(&self) {
        let leaked = self.gpu.leaked();
        if self.state.leaked.swap(leaked, Ordering::Relaxed) != leaked {
            eprintln!("racer: stage=gpu state=leaked total={leaked}");
        }
    }
}

/// State owned by the coordinator thread: discovery and imports.
struct Coordinator {
    engine: Arc<Engine>,
    uuids: Vec<[u8; 16]>,
    executors: Vec<std::thread::JoinHandle<()>>,
}

type Started = racer_gpu::Result<(Vec<DeviceInfo>, Vec<Arc<Queue>>)>;

fn coordinator_main(
    loader: Loader,
    jobs: Receiver<Job>,
    ready: Sender<Started>,
    state: HelperState,
) {
    let mut coordinator = match discover(loader) {
        Ok((gpu, contexts, usable)) => {
            let uuids = usable.iter().map(|device| device.uuid).collect();
            let devices: Vec<Arc<Device>> = contexts
                .into_iter()
                .map(|context| {
                    Arc::new(Device {
                        ordinal: context.ordinal(),
                        context,
                        queue: Arc::new(Queue::new(state.queue_depth)),
                    })
                })
                .collect();
            let queues = devices.iter().map(|device| device.queue.clone()).collect();
            let engine = Arc::new(Engine {
                gpu,
                devices,
                state,
            });
            let executors = engine
                .devices
                .iter()
                .filter_map(|device| spawn_executor(&engine, device))
                .collect();
            let _ = ready.send(Ok((usable, queues)));
            Coordinator {
                engine,
                uuids,
                executors,
            }
        }
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    drop(ready);
    while let Ok(job) = jobs.recv() {
        coordinator.run(job);
    }
    for device in &coordinator.engine.devices {
        device.queue.close();
    }
    for executor in std::mem::take(&mut coordinator.executors) {
        let _ = executor.join();
    }
    coordinator.engine.note_leaks();
}

/// Start GPU `device`'s executor thread.
fn spawn_executor(
    engine: &Arc<Engine>,
    device: &Arc<Device>,
) -> Option<std::thread::JoinHandle<()>> {
    let executor = Executor {
        engine: engine.clone(),
        device: device.clone(),
        requests: HashMap::new(),
    };
    let spawned = std::thread::Builder::new()
        .name(format!("racer-gpu-{}", device.ordinal))
        .spawn(move || executor.run());
    if spawned.is_err() {
        eprintln!(
            "racer: stage=gpu ordinal={} state=executor-failed",
            device.ordinal
        );
        device.queue.close();
    }
    spawned.ok()
}

/// Load the backend, log every GPU, and retain a context on each usable one.
fn discover(loader: Loader) -> racer_gpu::Result<Discovered> {
    let gpu = loader()?;
    let mut contexts = Vec::new();
    let mut usable = Vec::new();
    for device in gpu.devices()? {
        eprintln!(
            "racer: stage=gpu ordinal={} uuid={} pci_bus_id={} numa_node={} compute_mode={:?} usable={}",
            device.ordinal,
            device.display_id(),
            device.pci_bus_id,
            device.numa_node.map_or("unknown".into(), |n| n.to_string()),
            device.compute_mode,
            device.usable()
        );
        if !device.usable() {
            continue;
        }
        match gpu.context(device.ordinal) {
            Ok(context) => {
                contexts.push(context);
                usable.push(device);
            }
            Err(error) => eprintln!(
                "racer: stage=gpu ordinal={} state=skipped reason={error}",
                device.ordinal
            ),
        }
    }
    Ok((gpu, contexts, usable))
}

type Discovered = (racer_gpu::Gpu, Vec<racer_gpu::Context>, Vec<DeviceInfo>);

/// Map a GPU error on import to an HTTP-visible error.
fn import_error(error: racer_gpu::Error) -> Error {
    match error {
        racer_gpu::Error::WrongDevice => Error::NotImplemented,
        racer_gpu::Error::InvalidRequest
        | racer_gpu::Error::InvalidRange
        | racer_gpu::Error::Driver(_) => Error::InvalidRequest,
        racer_gpu::Error::OutOfMemory | racer_gpu::Error::Busy => Error::Overloaded,
        _ => Error::Unavailable,
    }
}

impl Coordinator {
    fn run(&mut self, job: Job) {
        match job {
            Job::Import {
                id,
                fd,
                allocation_size,
                window,
                gpu_uuid,
                reply,
            } => {
                let result = self.import(id, fd, allocation_size, window, gpu_uuid);
                self.engine.note_leaks();
                let _ = reply.send(result);
            }
            Job::Release { id, reply } => {
                let owner = self
                    .engine
                    .state
                    .owners
                    .lock()
                    .ok()
                    .and_then(|owners| owners.get(&id).copied());
                let forwarded = owner
                    .and_then(|ordinal| self.engine.device(ordinal).ok())
                    .map(|device| device.queue.clone());
                match forwarded {
                    Some(queue) => {
                        if let Err(error) = queue.control(Task::Release { id, reply }) {
                            eprintln!(
                                "racer: stage=gpu request={id} state=release-lost reason={error}"
                            );
                        }
                    }
                    // The import failed: there is nothing to release.
                    None => {
                        if let Some(reply) = reply {
                            let _ = reply.send(Ok(()));
                        }
                    }
                }
            }
            #[cfg(test)]
            Job::Run(f) => f(),
        }
    }

    /// Import the allocation on the GPU that owns it and hand it to that
    /// GPU's executor.
    fn import(
        &mut self,
        id: u64,
        fd: OwnedFd,
        size: u64,
        window: Range<u64>,
        gpu_uuid: Option<[u8; 16]>,
    ) -> Result<i32> {
        let devices = &self.engine.devices;
        let mut order: Vec<usize> = (0..devices.len()).collect();
        if let Some(uuid) = gpu_uuid {
            let Some(first) = self.uuids.iter().position(|known| *known == uuid) else {
                eprintln!(
                    "racer: stage=gpu state=import-skipped reason=unknown-gpu-uuid uuid={}",
                    racer_gpu::display_id(&uuid)
                );
                return Err(Error::NotImplemented);
            };
            order.retain(|&index| index != first);
            order.insert(0, first);
        }
        let mut last = racer_gpu::Error::WrongDevice;
        for (attempt, index) in order.into_iter().enumerate() {
            let device = &devices[index];
            let handle = fd.try_clone().map_err(|_| Error::Unavailable)?;
            match device.context.import(handle, size, window.clone()) {
                Ok(import) => {
                    if attempt > 0 && gpu_uuid.is_some() {
                        eprintln!(
                            "racer: stage=gpu state=uuid-mismatch ordinal={} uuid={}",
                            device.ordinal,
                            racer_gpu::display_id(&self.uuids[index])
                        );
                    }
                    let mut owners = self
                        .engine
                        .state
                        .owners
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    owners.insert(id, device.ordinal);
                    let adopted = device.queue.control(Task::Adopt {
                        id,
                        import: Arc::new(import),
                    });
                    if let Err(error) = adopted {
                        owners.remove(&id);
                        if error == Error::Overloaded {
                            self.engine
                                .state
                                .counters
                                .queue_full
                                .fetch_add(1, Ordering::Relaxed);
                        }
                        return Err(error);
                    }
                    return Ok(device.ordinal);
                }
                Err(racer_gpu::Error::WrongDevice) => continue,
                Err(error) => {
                    last = error;
                    break;
                }
            }
        }
        Err(import_error(last))
    }
}

/// A request imported on this executor's GPU.
struct Owned {
    import: Arc<racer_gpu::ImportedAllocation>,
}

/// Runs one GPU's control messages: adopts imports and releases them when
/// asked.
struct Executor {
    engine: Arc<Engine>,
    device: Arc<Device>,
    requests: HashMap<u64, Owned>,
}

impl Executor {
    fn run(mut self) {
        let _thread = self.engine.gpu.enter_thread();
        loop {
            let (tasks, closed) = self.device.queue.take(None);
            for task in tasks {
                self.accept(task);
            }
            if closed {
                break;
            }
        }
        self.shutdown();
    }

    fn accept(&mut self, task: Task) {
        match task {
            Task::Adopt { id, import } => {
                self.requests.insert(id, Owned { import });
            }
            Task::Release { id, reply } => self.release(id, reply),
        }
    }

    /// Drop request `id`'s import and answer `reply`.
    fn release(&mut self, id: u64, reply: Option<oneshot::Sender<Result<()>>>) {
        if let Ok(mut owners) = self.engine.state.owners.lock() {
            owners.remove(&id);
        }
        let before = self.engine.gpu.leaked();
        if let Some(Owned { import }) = self.requests.remove(&id) {
            drop(import);
        }
        self.engine.note_leaks();
        let result = if self.engine.gpu.leaked() == before {
            Ok(())
        } else {
            Err(Error::Unavailable)
        };
        if let Some(reply) = reply {
            let _ = reply.send(result);
        }
    }

    /// Release everything once the queue closed and every message answered.
    fn shutdown(&mut self) {
        let ids: Vec<u64> = self.requests.keys().copied().collect();
        for id in ids {
            self.release(id, None);
        }
        self.engine.note_leaks();
    }
}

#[cfg(test)]
pub(crate) mod testing {
    //! A GPU helper on simulated GPUs, for tests outside the client socket.
    use super::*;
    use std::cell::RefCell;

    thread_local! {
        /// The simulation, on the GPU coordinator thread only.
        static SIM: RefCell<Option<(racer_gpu::simulation::Simulation, racer_gpu::simulation::Environment)>> =
            const { RefCell::new(None) };
    }

    /// The coordinator thread's simulation. Call through [`GpuHelper::run`].
    pub(crate) fn simulation() -> racer_gpu::simulation::Simulation {
        SIM.with(|sim| sim.borrow().as_ref().unwrap().0.clone())
    }

    /// Allocate a fresh client allocation on GPU `ordinal`.
    pub(crate) fn allocate(helper: &GpuHelper, ordinal: i32, size: u64) -> OwnedFd {
        helper.run(move || simulation().allocate(ordinal, size))
    }

    /// Import a fresh allocation on GPU `ordinal`. Returns its request id and
    /// the client's descriptor.
    pub(crate) fn import(helper: &GpuHelper, ordinal: i32) -> (u64, OwnedFd) {
        let size = racer_gpu::simulation::GRANULARITY;
        let fd = allocate(helper, ordinal, size);
        let (id, answer) = helper
            .import(fd.try_clone().unwrap(), size, 0..size, None)
            .unwrap();
        assert_eq!(futures::executor::block_on(answer).unwrap(), Ok(ordinal));
        (id, fd)
    }

    /// Calls to `operation` in the trace from `from` on.
    pub(crate) fn calls(
        helper: &GpuHelper,
        from: usize,
        operation: racer_gpu::simulation::Operation,
    ) -> usize {
        helper.run(move || {
            simulation().trace()[from..]
                .iter()
                .filter(|event| event.operation == operation)
                .count()
        })
    }

    /// The current length of the simulation trace.
    pub(crate) fn trace_len(helper: &GpuHelper) -> usize {
        helper.run(|| simulation().trace().len())
    }

    /// Live simulated resources.
    pub(crate) fn live(helper: &GpuHelper) -> racer_gpu::simulation::Live {
        helper.run(|| simulation().live())
    }

    /// A loader on `count` simulated GPUs that counts its calls.
    pub(crate) fn counted_loader(count: u8, calls: &Arc<std::sync::atomic::AtomicUsize>) -> Loader {
        let calls = calls.clone();
        Box::new(move || {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let devices: Vec<racer_gpu::simulation::SimDevice> = (0..count)
                .map(racer_gpu::simulation::SimDevice::new)
                .collect();
            let simulation = racer_gpu::simulation::Simulation::new(devices);
            let environment = simulation.enter();
            SIM.with(|sim| *sim.borrow_mut() = Some((simulation, environment)));
            racer_gpu::Gpu::load()
        })
    }

    /// A required-mode helper on simulated GPUs with these NUMA nodes.
    pub(crate) fn helper(numa: &[Option<u32>]) -> Arc<GpuHelper> {
        helper_with(numa, |_| {})
    }

    /// A helper whose simulation `setup` prepares before the backend loads.
    pub(crate) fn helper_with(
        numa: &[Option<u32>],
        setup: impl FnOnce(&racer_gpu::simulation::Simulation) + Send + 'static,
    ) -> Arc<GpuHelper> {
        helper_with_options(numa, GpuOptions::default(), setup)
    }

    /// Like [`helper_with`], with startup options.
    pub(crate) fn helper_with_options(
        numa: &[Option<u32>],
        options: GpuOptions,
        setup: impl FnOnce(&racer_gpu::simulation::Simulation) + Send + 'static,
    ) -> Arc<GpuHelper> {
        let devices: Vec<racer_gpu::simulation::SimDevice> = numa
            .iter()
            .enumerate()
            .map(|(ordinal, node)| {
                let mut device = racer_gpu::simulation::SimDevice::new(ordinal as u8);
                device.numa_node = *node;
                device
            })
            .collect();
        GpuHelper::start_with_options(
            GpuMode::Required,
            options,
            Box::new(move || {
                let simulation = racer_gpu::simulation::Simulation::new(devices);
                setup(&simulation);
                let environment = simulation.enter();
                SIM.with(|sim| *sim.borrow_mut() = Some((simulation, environment)));
                racer_gpu::Gpu::load()
            }),
        )
        .unwrap()
        .unwrap()
    }
}

#[cfg(all(test, feature = "cuda"))]
pub(crate) mod hardware;

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;

    #[test]
    fn queue_wake_ends_a_wait_early() {
        let queue = Arc::new(Queue::new(1));
        let waker = queue.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(20));
            waker.wake();
        });
        let started = std::time::Instant::now();
        let (tasks, closed) = queue.take(Some(std::time::Duration::from_secs(30)));
        handle.join().unwrap();
        assert!(tasks.is_empty() && !closed);
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
    }

    #[test]
    fn helper_reports_devices_and_no_leaks() {
        let helper = helper(&[None, Some(1)]);
        assert_eq!(helper.devices().len(), 2);
        assert_eq!(helper.devices()[1].numa_node, Some(1));
        assert!(helper.leaked() == 0);
    }

    #[test]
    fn full_queue_is_overloaded() {
        use racer_gpu::simulation::{GRANULARITY, SimDevice, Simulation};
        let simulation = Simulation::new(vec![SimDevice::new(0)]);
        let _environment = simulation.enter();
        let gpu = racer_gpu::Gpu::load().unwrap();
        let context = gpu.context(0).unwrap();
        let import = Arc::new(
            context
                .import(
                    simulation.allocate(0, GRANULARITY),
                    GRANULARITY,
                    0..GRANULARITY,
                )
                .unwrap(),
        );
        let queue = Queue::new(1);
        let (reply, _answer) = oneshot::channel();
        queue
            .control(Task::Release {
                id: 1,
                reply: Some(reply),
            })
            .unwrap();
        assert_eq!(
            queue.control(Task::Adopt { id: 2, import }),
            Err(Error::Overloaded)
        );
        let (reply, _answer) = oneshot::channel();
        queue
            .control(Task::Release {
                id: 3,
                reply: Some(reply),
            })
            .unwrap();
        assert_eq!(queue.queued(), 2);
    }

    #[test]
    fn release_after_import_reports_success() {
        let helper = helper(&[None]);
        let (id, fd) = import(&helper, 0);
        assert_eq!(helper.open_requests(), 1);
        let (reply, done) = oneshot::channel();
        helper.release(id, Some(reply)).unwrap();
        assert_eq!(futures::executor::block_on(done).unwrap(), Ok(()));
        assert_eq!(helper.open_requests(), 0);
        assert_eq!(live(&helper).imports, 0);
        assert_eq!(helper.leaked(), 0);
        drop(fd);
    }

    #[test]
    fn release_before_import_answer_is_forwarded() {
        let helper = helper(&[None]);
        let size = racer_gpu::simulation::GRANULARITY;
        let fd = allocate(&helper, 0, size);
        let (id, answer) = helper
            .import(fd.try_clone().unwrap(), size, 0..size, None)
            .unwrap();
        let (reply, done) = oneshot::channel();
        helper.release(id, Some(reply)).unwrap();
        assert_eq!(futures::executor::block_on(answer).unwrap(), Ok(0));
        assert_eq!(futures::executor::block_on(done).unwrap(), Ok(()));
        assert_eq!(helper.open_requests(), 0);
        assert_eq!(live(&helper).imports, 0);
        assert_eq!(helper.leaked(), 0);
        drop(fd);
    }

    fn uuid_field(index: u8) -> [u8; 16] {
        [index; 16]
    }

    /// Import an allocation on GPU `ordinal` with an optional UUID, returning
    /// the answer and the number of import attempts the coordinator made.
    fn import_on_four_gpus(
        helper: &GpuHelper,
        ordinal: i32,
        uuid: Option<u8>,
    ) -> (Result<i32>, usize) {
        let size = racer_gpu::simulation::GRANULARITY;
        let fd = allocate(helper, ordinal, size);
        let from = trace_len(helper);
        let (id, answer) = helper
            .import(fd, size, 0..size, uuid.map(uuid_field))
            .unwrap();
        let answer = futures::executor::block_on(answer).unwrap();
        let imports = calls(helper, from, racer_gpu::simulation::Operation::Import);
        if answer.is_ok() {
            let (reply, done) = oneshot::channel();
            helper.release(id, Some(reply)).unwrap();
            assert_eq!(futures::executor::block_on(done).unwrap(), Ok(()));
        }
        (answer, imports)
    }

    #[test]
    fn import_uuid_selects_a_nonzero_ordinal_first() {
        let helper = helper(&[None; 4]);
        let (answer, imports) = import_on_four_gpus(&helper, 3, Some(3));
        assert_eq!(answer, Ok(3));
        assert_eq!(imports, 1, "only the named GPU is tried");
    }

    #[test]
    fn import_without_uuid_tries_each_gpu() {
        let helper = helper(&[None; 4]);
        let (answer, imports) = import_on_four_gpus(&helper, 3, None);
        assert_eq!(answer, Ok(3));
        assert_eq!(imports, 4);
    }

    #[test]
    fn import_unknown_uuid_is_not_implemented() {
        let helper = helper(&[None; 4]);
        let (answer, imports) = import_on_four_gpus(&helper, 3, Some(9));
        assert_eq!(answer, Err(Error::NotImplemented));
        assert_eq!(imports, 0, "nothing is imported");
    }

    #[test]
    fn import_wrong_uuid_still_finds_the_owning_gpu() {
        let helper = helper(&[None; 4]);
        let (answer, imports) = import_on_four_gpus(&helper, 2, Some(1));
        assert_eq!(answer, Ok(2));
        // GPU 1 first, then 0, then 2.
        assert_eq!(imports, 3);
    }

    #[test]
    fn shutdown_releases_imports() {
        let helper = helper(&[None]);
        let simulation = helper.run(simulation);
        let (_id, fd) = import(&helper, 0);
        assert_eq!(simulation.live().imports, 1);
        drop(helper);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while simulation.live().imports != 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(simulation.live().imports, 0);
        drop(fd);
    }
}
