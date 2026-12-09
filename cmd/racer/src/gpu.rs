//! GPU helper: a coordinator thread and one executor thread per GPU.
//!
//! The coordinator (`racer-gpu`) loads the CUDA driver, discovers GPUs and
//! imports client allocations. Each GPU's executor (`racer-gpu-N`) owns the
//! imports handed to it, runs device-to-device copies on its streams, and
//! answers on one-shot channels. I/O threads never block on CUDA.
//!
//! A copy imports its source and destination allocations, each on the GPU
//! that owns it, and runs on the destination GPU's executor. When the two
//! are on different GPUs the coordinator first checks that the destination
//! GPU can read the source GPU's memory and grants it read access to the
//! source mapping. If it cannot, the copy fails before any device work.
//!
//! An executor keeps up to [`STREAMS`] copies in flight, each on its own
//! stream (a lane), and learns that a copy completed by polling the fence
//! recorded after it. Fence events come from a per-GPU
//! [`racer_gpu::EventPool`]. With nothing in flight it sleeps on its
//! crossbeam channel; with fences pending it naps between polls, from
//! [`POLL_MIN`] doubling to [`POLL_MAX`], and a completed copy's host
//! callback wakes it at once.
//!
//! Each executor accepts a bounded number of new imports and copies: at most
//! `queue_depth` messages ([`QUEUE_DEPTH`] by default) may wait for one GPU
//! before more are refused with [`Error::Overloaded`], and at most
//! `max_copies` copies ([`MAX_OPEN`] by default) may be open in the process.
//! A release is always accepted and waits behind messages already queued,
//! so it is handled after its import is adopted or its copy queued.
//!
//! A copy's imports stay mapped until the copy completes: the stream holds
//! them while the copy is queued and hands them to the fence, which keeps
//! them until the copy completes. A release that arrives while a copy runs,
//! for example after the client disconnected, waits for it; one that
//! arrives before the copy started cancels it. `racer_gpu` leaks and counts
//! anything whose release fails, so memory a GPU may still read or write is
//! never unmapped. When the helper is dropped, the executors finish and
//! answer every queued message before they exit.

use crate::config::GpuMode;
use crate::error::Error;
use crate::error::Result;
use crossbeam_channel::{Receiver, Sender};
use futures::channel::oneshot;
use racer_gpu::DeviceInfo;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::ops::Range;
use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::task::Poll;
use std::time::Duration;

/// Copies open at once in the process by default, from submission until
/// their imports are released. More get [`Error::Overloaded`].
pub const MAX_OPEN: usize = 256;

/// Streams each GPU executor keeps copies in flight on.
const STREAMS: usize = 4;

/// New imports and copies each GPU executor accepts before the coordinator
/// gets [`Error::Overloaded`].
pub const QUEUE_DEPTH: usize = 128;

/// Idle CUDA events each GPU keeps for fences.
const IDLE_EVENTS: usize = 2 * STREAMS + 4;

/// Shortest and longest nap between fence polls while copies are in flight.
const POLL_MIN: Duration = Duration::from_micros(20);
const POLL_MAX: Duration = Duration::from_micros(100);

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
    /// New imports and copies each GPU executor accepts before
    /// [`Error::Overloaded`]. See [`QUEUE_DEPTH`].
    pub queue_depth: usize,

    /// Copies open at once before [`Error::Overloaded`]. See [`MAX_OPEN`].
    pub max_copies: usize,
}

impl Default for GpuOptions {
    fn default() -> Self {
        Self {
            queue_depth: QUEUE_DEPTH,
            max_copies: MAX_OPEN,
        }
    }
}

/// One side of a GPU copy: a client allocation and where the copy starts.
pub struct CopySide {
    /// The allocation, exported as a POSIX descriptor.
    pub fd: OwnedFd,

    /// The size the client passed to `cuMemCreate`.
    pub allocation_size: u64,

    /// Where the copy reads or writes in the allocation.
    pub offset: u64,
}

/// How a GPU copy ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CopyOutcome {
    /// The copy completed: the fence after it on the destination GPU's
    /// stream completed.
    Done,

    /// No device work was submitted, so the destination is unchanged. The
    /// error says why: [`Error::InvalidRequest`] for a bad descriptor or
    /// size, [`Error::NotImplemented`] when an allocation is on a GPU the
    /// helper does not use or the destination GPU cannot read the source
    /// GPU, [`Error::Overloaded`] when too much is queued, and
    /// [`Error::Canceled`] when the copy was released before it started.
    Untouched(Error),

    /// The copy was submitted and then failed, so the destination window
    /// holds unknown bytes.
    Unknown,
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
    Copy {
        id: u64,
        source: CopySide,
        destination: CopySide,
        length: u64,
        reply: oneshot::Sender<CopyOutcome>,
    },
    Release {
        id: u64,
        reply: Option<oneshot::Sender<Result<()>>>,
    },
    #[cfg(test)]
    Run(Box<dyn FnOnce() + Send>),
}

/// A copy for its destination GPU's executor.
struct CopyTask {
    id: u64,
    source_offset: u64,
    destination_offset: u64,
    length: u64,
    reply: oneshot::Sender<CopyOutcome>,
}

/// A message to a GPU executor.
enum Task {
    Adopt {
        id: u64,
        import: Arc<racer_gpu::ImportedAllocation>,
    },
    Copy {
        source: Arc<racer_gpu::ImportedAllocation>,
        destination: Arc<racer_gpu::ImportedAllocation>,
        task: CopyTask,
    },
    Release {
        id: u64,
        reply: Option<oneshot::Sender<Result<()>>>,
    },
}

/// A GPU executor's inbox, built from crossbeam channels. Control messages
/// are unbounded so a release is never refused, but a new import or copy is
/// refused once `depth` messages are already queued.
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

    /// Wake the executor to check its queue and fences. Called on CUDA's
    /// completion thread, so it never blocks.
    fn wake(&self) {
        let _ = self.wake.try_send(());
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Whether the executor takes a message now: [`Error::Unavailable`] once
    /// closed, and [`Error::Overloaded`] for new `work` (an import or a copy)
    /// when `depth` messages are already queued.
    fn admit(&self, work: bool) -> Result<()> {
        if self.is_closed() {
            return Err(Error::Unavailable);
        }
        if work && self.queued() >= self.depth {
            return Err(Error::Overloaded);
        }
        Ok(())
    }

    /// Queue a message without checking [`Self::admit`]. Hands it back if
    /// the executor is gone.
    fn push(&self, task: Task) -> std::result::Result<(), Task> {
        self.control
            .send(task)
            .map_err(|error| error.into_inner())?;
        self.wake();
        Ok(())
    }

    /// Queue a control message. A new import or copy gets
    /// [`Error::Overloaded`] when `depth` messages are already queued; a
    /// release is always accepted. Both get [`Error::Unavailable`] once
    /// closed.
    fn control(&self, task: Task) -> Result<()> {
        self.admit(!matches!(&task, Task::Release { .. }))?;
        self.push(task).map_err(|_| Error::Unavailable)
    }

    /// Messages queued for this executor now.
    fn queued(&self) -> usize {
        self.control.len()
    }

    /// Take queued messages. With nothing queued, wait for one: up to `wait`,
    /// or until one arrives or the queue closes when `wait` is `None`. Also
    /// returns whether the queue is closed.
    fn take(&self, wait: Option<Duration>) -> (Vec<Task>, bool) {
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
    copies: Arc<AtomicUsize>,
    max_copies: usize,
    streams: Arc<AtomicUsize>,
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
        let copies = Arc::new(AtomicUsize::new(0));
        let streams = Arc::new(AtomicUsize::new(0));
        let state = HelperState {
            leaked: leaked.clone(),
            counters: counters.clone(),
            queue_depth: options.queue_depth.max(1),
            owners: owners.clone(),
            copies: copies.clone(),
            streams: streams.clone(),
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
            "racer: stage=gpu state=enabled usable={} streams={} queue_depth={} max_copies={}",
            devices.len(),
            STREAMS,
            options.queue_depth.max(1),
            options.max_copies,
        );
        Ok(Some(Arc::new(Self {
            jobs,
            devices,
            next: AtomicU64::new(1),
            leaked,
            shared: Arc::new(shared),
            counters,
            owners,
            copies,
            max_copies: options.max_copies,
            streams,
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

    /// Requests whose imports the helper's executors currently hold: plain
    /// imports and copies.
    pub fn open_requests(&self) -> usize {
        self.owners.lock().map_or(0, |owners| owners.len())
    }

    /// Copies submitted and not yet released.
    pub fn open_copies(&self) -> usize {
        self.copies.load(Ordering::Acquire)
    }

    /// Streams the executors hold now.
    pub fn executor_streams(&self) -> usize {
        self.streams.load(Ordering::Relaxed)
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

    /// Copy `length` bytes from `source` to `destination`, both client
    /// allocations on GPUs this helper uses. Fails at once, before any
    /// device work, with [`Error::InvalidRequest`] when a side's
    /// `offset + length` is outside its allocation or `length` is zero, and
    /// with [`Error::Overloaded`] when `max_copies` copies are open. The
    /// returned [`GpuCopy`] resolves to the outcome.
    pub fn copy(
        self: &Arc<Self>,
        source: CopySide,
        destination: CopySide,
        length: u64,
    ) -> Result<GpuCopy> {
        for side in [&source, &destination] {
            side.offset
                .checked_add(length)
                .filter(|&end| length != 0 && end <= side.allocation_size)
                .ok_or(Error::InvalidRequest)?;
        }
        if self.copies.fetch_add(1, Ordering::AcqRel) >= self.max_copies {
            self.copies.fetch_sub(1, Ordering::AcqRel);
            return Err(Error::Overloaded);
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (reply, answer) = oneshot::channel();
        if let Err(error) = self.send(Job::Copy {
            id,
            source,
            destination,
            length,
            reply,
        }) {
            self.copies.fetch_sub(1, Ordering::AcqRel);
            return Err(error);
        }
        Ok(GpuCopy {
            helper: self.clone(),
            id,
            answer,
            settled: false,
            canceled: false,
        })
    }

    fn send(&self, job: Job) -> Result<()> {
        self.jobs.send(job).map_err(|_| Error::Unavailable)
    }

    fn note_queue_full(&self) {
        self.counters.queue_full.fetch_add(1, Ordering::Relaxed);
    }

    /// Release request `id`: on its executor, behind its work, or through the
    /// coordinator when its import or copy has not been handed over yet. A
    /// copy that has not started is canceled; a running one is released
    /// once it completes, and `reply` answers then.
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

/// A submitted copy. Awaiting it gives the [`CopyOutcome`]. Dropping it
/// before then cancels the copy: one not yet on the GPU never runs, and one
/// already on the GPU keeps its imports mapped until it completes.
pub struct GpuCopy {
    helper: Arc<GpuHelper>,
    id: u64,
    answer: oneshot::Receiver<CopyOutcome>,
    settled: bool,
    canceled: bool,
}

impl GpuCopy {
    /// The helper's id for this copy.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Ask the helper to drop the copy if it has not started on the GPU.
    /// The outcome still arrives: `Untouched(Canceled)` when the copy was
    /// dropped, otherwise how it ended.
    pub fn cancel(&mut self) {
        if !self.canceled && !self.settled {
            self.canceled = true;
            let _ = self.helper.release(self.id, None);
        }
    }
}

impl std::future::Future for GpuCopy {
    type Output = CopyOutcome;

    fn poll(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<CopyOutcome> {
        let this = self.get_mut();
        match std::pin::Pin::new(&mut this.answer).poll(cx) {
            Poll::Ready(outcome) => {
                this.settled = true;
                // A lost answer cannot prove the copy never ran.
                Poll::Ready(outcome.unwrap_or(CopyOutcome::Unknown))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Drop for GpuCopy {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Shared handles the GPU threads start with.
struct HelperState {
    leaked: Arc<AtomicU64>,
    counters: Arc<GpuCounters>,
    queue_depth: usize,
    owners: Arc<Mutex<HashMap<u64, i32>>>,
    copies: Arc<AtomicUsize>,
    streams: Arc<AtomicUsize>,
}

/// One GPU, shared by the coordinator and its executor.
struct Device {
    ordinal: i32,
    context: racer_gpu::Context,
    events: racer_gpu::EventPool,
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
    /// `(source, destination)` GPU pairs already logged as unable to copy,
    /// so a client that keeps asking does not flood the log.
    unreachable: HashSet<(i32, i32)>,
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
                        events: context.event_pool(IDLE_EVENTS),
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
                unreachable: HashSet::new(),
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
        lanes: (0..STREAMS).map(|_| Lane::default()).collect(),
        waiting: VecDeque::new(),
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
            Job::Copy {
                id,
                source,
                destination,
                length,
                reply,
            } => {
                let task = CopyTask {
                    id,
                    source_offset: source.offset,
                    destination_offset: destination.offset,
                    length,
                    reply,
                };
                self.copy(task, source, destination);
                self.engine.note_leaks();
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
                    // The import or copy failed: there is nothing to release.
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

    /// Import `fd` on the GPU that owns it, trying the GPU named by
    /// `gpu_uuid` first. Returns the GPU's index and the import.
    fn find(
        &self,
        fd: OwnedFd,
        size: u64,
        window: Range<u64>,
        gpu_uuid: Option<[u8; 16]>,
    ) -> Result<(usize, racer_gpu::ImportedAllocation)> {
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
                    return Ok((index, import));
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
        let (index, import) = self.find(fd, size, window, gpu_uuid)?;
        let device = &self.engine.devices[index];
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
        Ok(device.ordinal)
    }

    /// Import both sides of a copy and hand it to the destination GPU's
    /// executor. Every failure here is answered before any device work.
    fn copy(&mut self, task: CopyTask, source: CopySide, destination: CopySide) {
        let (index, source, destination) = match self.prepare(&task, source, destination) {
            Ok(prepared) => prepared,
            Err(error) => return self.refuse(task, error),
        };
        let device = self.engine.devices[index].clone();
        let mut owners = self
            .engine
            .state
            .owners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Err(error) = device.queue.admit(true) {
            drop(owners);
            if error == Error::Overloaded {
                self.engine
                    .state
                    .counters
                    .queue_full
                    .fetch_add(1, Ordering::Relaxed);
            }
            drop((source, destination));
            return self.refuse(task, error);
        }
        // Registered under the lock, so a release that finds the owner is
        // queued behind the copy.
        let id = task.id;
        owners.insert(id, device.ordinal);
        let pushed = device.queue.push(Task::Copy {
            source: Arc::new(source),
            destination: Arc::new(destination),
            task,
        });
        if let Err(Task::Copy { task, .. }) = pushed {
            owners.remove(&id);
            drop(owners);
            self.refuse(task, Error::Unavailable);
        }
    }

    /// Import both sides and, when they are on different GPUs, let the
    /// destination GPU read the source. Returns the destination GPU's index
    /// and both imports.
    fn prepare(
        &mut self,
        task: &CopyTask,
        source: CopySide,
        destination: CopySide,
    ) -> Result<(
        usize,
        racer_gpu::ImportedAllocation,
        racer_gpu::ImportedAllocation,
    )> {
        let window = |offset: u64| offset..offset.saturating_add(task.length);
        let (owner, source) = self.find(
            source.fd,
            source.allocation_size,
            window(task.source_offset),
            None,
        )?;
        let (reader, destination) = self.find(
            destination.fd,
            destination.allocation_size,
            window(task.destination_offset),
            None,
        )?;
        if owner != reader {
            let devices = &self.engine.devices;
            let (from, to) = (&devices[owner], &devices[reader]);
            // Access is granted on the source mapping, which the whole
            // process shares, before the copy is queued on the reader.
            let refused = match to.context.can_access_peer(&from.context) {
                Ok(true) => source
                    .grant_read(&to.context)
                    .err()
                    .map(|error| format!("grant-failed error={error}")),
                Ok(false) => Some("no-peer-access".into()),
                Err(error) => Some(format!("peer-query-failed error={error}")),
            };
            if let Some(reason) = refused {
                if self.unreachable.insert((from.ordinal, to.ordinal)) {
                    eprintln!(
                        "racer: stage=gpu state=copy-refused source={} destination={} reason={reason}",
                        from.ordinal, to.ordinal
                    );
                }
                return Err(Error::NotImplemented);
            }
        }
        Ok((reader, source, destination))
    }

    /// Answer a copy that never reached an executor.
    fn refuse(&self, task: CopyTask, error: Error) {
        self.engine.state.copies.fetch_sub(1, Ordering::AcqRel);
        let _ = task.reply.send(CopyOutcome::Untouched(error));
    }
}

/// What a request holds on this executor's GPU.
enum Held {
    Import {
        _import: Arc<racer_gpu::ImportedAllocation>,
    },
    Copy {
        source: Arc<racer_gpu::ImportedAllocation>,
        destination: Arc<racer_gpu::ImportedAllocation>,
    },
}

/// A request handed to this executor.
struct Owned {
    held: Held,
    /// A copy of this request is queued on a lane.
    busy: bool,
    /// A release that waits for the running copy.
    release: Option<Option<oneshot::Sender<Result<()>>>>,
}

/// One stream of an executor and the copy running on it.
#[derive(Default)]
struct Lane {
    stream: Option<racer_gpu::Stream>,
    running: Option<Running>,
}

/// A copy whose device work is queued on a lane. The fence holds its
/// imports until the work completes.
struct Running {
    task: CopyTask,
    fence: racer_gpu::Fence,
}

/// Runs one GPU's control messages and copies: up to [`STREAMS`] copies at
/// once, each on its own stream, completed by polling fences.
struct Executor {
    engine: Arc<Engine>,
    device: Arc<Device>,
    lanes: Vec<Lane>,
    waiting: VecDeque<CopyTask>,
    requests: HashMap<u64, Owned>,
}

impl Executor {
    fn run(mut self) {
        let _thread = self.engine.gpu.enter_thread();
        let mut nap = POLL_MIN;
        loop {
            let running = self.running();
            let wait = (running || !self.waiting.is_empty()).then_some(nap);
            let (tasks, closed) = self.device.queue.take(wait);
            let arrived = !tasks.is_empty();
            for task in tasks {
                self.accept(task);
            }
            let completed = self.poll();
            self.dispatch();
            if closed && !self.running() && self.waiting.is_empty() {
                break;
            }
            nap = if arrived || completed {
                POLL_MIN
            } else {
                (nap * 2).min(POLL_MAX)
            };
        }
        self.shutdown();
    }

    fn running(&self) -> bool {
        self.lanes.iter().any(|lane| lane.running.is_some())
    }

    fn accept(&mut self, task: Task) {
        match task {
            Task::Adopt { id, import } => {
                self.requests.insert(
                    id,
                    Owned {
                        held: Held::Import { _import: import },
                        busy: false,
                        release: None,
                    },
                );
            }
            Task::Copy {
                source,
                destination,
                task,
            } => {
                self.requests.insert(
                    task.id,
                    Owned {
                        held: Held::Copy {
                            source,
                            destination,
                        },
                        busy: false,
                        release: None,
                    },
                );
                self.waiting.push_back(task);
            }
            Task::Release { id, reply } => {
                // A copy that has not started is canceled: nothing was
                // submitted, so its imports go at once.
                if let Some(position) = self.waiting.iter().position(|task| task.id == id) {
                    let task = self.waiting.remove(position).expect("present");
                    if let Some(owned) = self.requests.get_mut(&id) {
                        owned.release = Some(reply);
                    }
                    self.finish(task, CopyOutcome::Untouched(Error::Canceled));
                    return;
                }
                match self.requests.get_mut(&id) {
                    Some(owned) if owned.busy => owned.release = Some(reply),
                    Some(_) => self.release(id, reply),
                    None => {
                        if let Some(reply) = reply {
                            let _ = reply.send(Ok(()));
                        }
                    }
                }
            }
        }
    }

    /// Drop request `id`'s imports and answer `reply`. Imports a fence or
    /// stream still holds stay mapped until that work completes.
    fn release(&mut self, id: u64, reply: Option<oneshot::Sender<Result<()>>>) {
        if let Ok(mut owners) = self.engine.state.owners.lock() {
            owners.remove(&id);
        }
        let before = self.engine.gpu.leaked();
        if let Some(owned) = self.requests.remove(&id) {
            if matches!(owned.held, Held::Copy { .. }) {
                self.engine.state.copies.fetch_sub(1, Ordering::AcqRel);
            }
            drop(owned);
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

    /// Release a copy's imports, then answer it and any release that waited
    /// for it. The imports go first, so a caller that sees the outcome finds
    /// them released.
    fn finish(&mut self, task: CopyTask, outcome: CopyOutcome) {
        let CopyTask { id, reply, .. } = task;
        let waiter = self
            .requests
            .get_mut(&id)
            .and_then(|owned| owned.release.take())
            .flatten();
        self.release(id, waiter);
        let _ = reply.send(outcome);
    }

    /// Finish every running copy whose fence completed or failed.
    fn poll(&mut self) -> bool {
        let mut completed = false;
        for index in 0..self.lanes.len() {
            let Some(running) = self.lanes[index].running.as_ref() else {
                continue;
            };
            match running.fence.poll() {
                Ok(false) => {}
                Ok(true) => {
                    completed = true;
                    let Running { task, fence } =
                        self.lanes[index].running.take().expect("running");
                    drop(fence);
                    self.finish(task, CopyOutcome::Done);
                }
                Err(error) => {
                    completed = true;
                    let Running { task, fence } =
                        self.lanes[index].running.take().expect("running");
                    eprintln!(
                        "racer: stage=gpu ordinal={} request={} state=copy-failed reason={error}",
                        self.device.ordinal, task.id
                    );
                    self.fail(index, task, Some(fence));
                }
            }
        }
        completed
    }

    /// Fail a copy after some of its work may have been queued on lane
    /// `index`. The stream is synchronized first so nothing queued still
    /// uses the imports. If that fails, the stream and the imports it holds
    /// are leaked; a fence that cannot be synchronized leaks its holds too.
    fn fail(&mut self, index: usize, task: CopyTask, fence: Option<racer_gpu::Fence>) {
        let lane = &mut self.lanes[index];
        let drained = lane
            .stream
            .as_ref()
            .is_none_or(|stream| stream.synchronize().is_ok());
        if !drained && let Some(stream) = lane.stream.take() {
            self.engine.state.streams.fetch_sub(1, Ordering::Relaxed);
            stream.leak();
        }
        drop(fence);
        self.engine.note_leaks();
        self.finish(task, CopyOutcome::Unknown);
    }

    /// Start waiting copies on idle lanes, in arrival order.
    fn dispatch(&mut self) {
        while !self.waiting.is_empty() {
            let Some(index) = self.lanes.iter().position(|lane| lane.running.is_none()) else {
                return;
            };
            let task = self.waiting.pop_front().expect("waiting");
            self.begin(index, task);
        }
    }

    /// Queue `task` on lane `index`.
    fn begin(&mut self, index: usize, task: CopyTask) {
        let Some(owned) = self.requests.get_mut(&task.id) else {
            return self.finish(task, CopyOutcome::Untouched(Error::Internal));
        };
        let Held::Copy {
            source,
            destination,
        } = &owned.held
        else {
            return self.finish(task, CopyOutcome::Untouched(Error::Internal));
        };
        let (source, destination) = (source.clone(), destination.clone());
        if self.lanes[index].stream.is_none() {
            match self.device.context.stream() {
                Ok(stream) => {
                    self.engine.state.streams.fetch_add(1, Ordering::Relaxed);
                    self.lanes[index].stream = Some(stream);
                }
                Err(error) => {
                    eprintln!(
                        "racer: stage=gpu ordinal={} state=stream-failed reason={error}",
                        self.device.ordinal
                    );
                    return self.finish(task, CopyOutcome::Untouched(Error::Unavailable));
                }
            }
        }
        if let Some(owned) = self.requests.get_mut(&task.id) {
            owned.busy = true;
        }
        match self.queue_copy(index, &task, &source, &destination) {
            Ok(fence) => self.lanes[index].running = Some(Running { task, fence }),
            Err(error) => {
                eprintln!(
                    "racer: stage=gpu ordinal={} request={} state=copy-failed reason={error}",
                    self.device.ordinal, task.id
                );
                self.fail(index, task, None);
            }
        }
    }

    /// Queue the copy on lane `index`'s stream and fence it.
    fn queue_copy(
        &self,
        index: usize,
        task: &CopyTask,
        source: &racer_gpu::ImportedAllocation,
        destination: &racer_gpu::ImportedAllocation,
    ) -> racer_gpu::Result<racer_gpu::Fence> {
        let stream = self.lanes[index]
            .stream
            .as_ref()
            .ok_or(racer_gpu::Error::InvalidRequest)?;
        stream.copy(
            destination,
            task.destination_offset,
            source,
            task.source_offset,
            task.length,
        )?;
        self.fence(stream)
    }

    /// Fence the work queued so far on `stream`, and ask CUDA to wake this
    /// executor when it completes.
    fn fence(&self, stream: &racer_gpu::Stream) -> racer_gpu::Result<racer_gpu::Fence> {
        let fence = stream.fence_in(&self.device.events)?;
        let queue = self.device.queue.clone();
        let _ = stream.on_complete(Box::new(move || queue.wake()));
        Ok(fence)
    }

    /// Release everything once the queue closed and every copy answered.
    fn shutdown(&mut self) {
        let ids: Vec<u64> = self.requests.keys().copied().collect();
        for id in ids {
            self.release(id, None);
        }
        let streams = &self.engine.state.streams;
        for lane in self.lanes.drain(..) {
            if lane.stream.is_some() {
                streams.fetch_sub(1, Ordering::Relaxed);
            }
        }
        self.engine.note_leaks();
    }
}

#[cfg(test)]
pub(crate) mod testing {
    //! A GPU helper on simulated GPUs, for tests outside the client socket.
    use super::*;
    use racer_gpu::simulation::SimDevice;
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

    /// One side of a copy on `fd`.
    pub(crate) fn side(fd: &OwnedFd, allocation_size: u64, offset: u64) -> CopySide {
        CopySide {
            fd: fd.try_clone().unwrap(),
            allocation_size,
            offset,
        }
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

    /// Wait until no request holds GPU resources, then check nothing leaked
    /// or was unmapped under queued work. Contexts and executor streams
    /// stay.
    pub(crate) fn assert_released(helper: &GpuHelper) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let live = live(helper);
            let settled = live.imports == 0
                && live.streams == helper.executor_streams()
                && helper.open_requests() == 0
                && helper.open_copies() == 0;
            if settled {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "{live:?} open={} copies={}",
                helper.open_requests(),
                helper.open_copies()
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(helper.leaked(), 0);
        assert_eq!(helper.run(|| simulation().violations()), 0);
    }

    /// A loader on `count` simulated GPUs that counts its calls.
    pub(crate) fn counted_loader(count: u8, calls: &Arc<std::sync::atomic::AtomicUsize>) -> Loader {
        let calls = calls.clone();
        Box::new(move || {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let devices: Vec<SimDevice> = (0..count).map(SimDevice::new).collect();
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
        let devices: Vec<SimDevice> = numa
            .iter()
            .enumerate()
            .map(|(ordinal, node)| {
                let mut device = SimDevice::new(ordinal as u8);
                device.numa_node = *node;
                device
            })
            .collect();
        helper_on(devices, options, setup)
    }

    /// A required-mode helper on these simulated GPUs.
    pub(crate) fn helper_on(
        devices: Vec<SimDevice>,
        options: GpuOptions,
        setup: impl FnOnce(&racer_gpu::simulation::Simulation) + Send + 'static,
    ) -> Arc<GpuHelper> {
        GpuHelper::start_with_options(GpuMode::Required, options, loader_on(devices, setup))
            .unwrap()
            .unwrap()
    }

    /// A loader on these simulated GPUs, prepared by `setup`.
    pub(crate) fn loader_on(
        devices: Vec<SimDevice>,
        setup: impl FnOnce(&racer_gpu::simulation::Simulation) + Send + 'static,
    ) -> Loader {
        Box::new(move || {
            let simulation = racer_gpu::simulation::Simulation::new(devices);
            setup(&simulation);
            let environment = simulation.enter();
            SIM.with(|sim| *sim.borrow_mut() = Some((simulation, environment)));
            racer_gpu::Gpu::load()
        })
    }
}

#[cfg(all(test, feature = "cuda"))]
pub(crate) mod hardware;

#[cfg(test)]
mod tests;
