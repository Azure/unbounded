//! `gpu-read` backend: a coordinator thread and one executor thread per GPU.
//!
//! The read path verifies and decrypts every page on the CPU, then hands the
//! verified plaintext to this backend. The coordinator (`racer-gpu`) loads the
//! CUDA driver, discovers GPUs and imports client allocations; each GPU's
//! executor (`racer-gpu-N`) copies plaintext into the imported allocation and
//! answers on a one-shot channel. I/O threads never block on CUDA.
//!
//! An executor keeps up to [`STREAMS`] copies in flight, each on its own
//! stream (a lane), and learns that a copy completed by polling the fence
//! recorded after it. Fence events come from a per-GPU
//! [`racer_gpu::EventPool`]. With nothing in flight it sleeps on its
//! crossbeam channel; with fences pending it naps between polls, from
//! [`POLL_MIN`] doubling to [`POLL_MAX`], and a completed copy's host callback
//! wakes it at once.
//!
//! Each executor's queue is bounded: at most `queue_depth` page jobs
//! ([`QUEUE_DEPTH`] by default) may be queued or running on one GPU; more are
//! refused with [`Error::Overloaded`]. A request has at most one page running
//! at a time, so its pages land in order. [`MAX_OPEN`] bounds requests.
//!
//! When a request ends without [`DirectSink::finish`] (for example the client
//! disconnected), dropping its sink queues a release behind its pages. The
//! executor drops the import once they are answered. `racer_gpu` leaks and
//! counts anything whose release fails, so memory a GPU may still write is
//! never freed. When the helper is dropped, the executors finish and answer
//! every queued page before they exit.

use crate::client::direct::Destination;
use crate::client::direct::DirectPage;
use crate::client::direct::DirectSink;
use crate::client::direct::GpuService;
use crate::config::GpuMode;
use crate::error::Error;
use crate::error::Operation;
use crate::error::Result;
use crate::memory::VerifiedPage;
use crate::model::PAGE_BYTES;
use crate::runtime::RequestScope;
use crossbeam_channel::{Receiver, Sender, TrySendError};
use futures::channel::oneshot;
use racer_gpu::DeviceInfo;
use std::collections::HashMap;
use std::ops::Range;
use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::task::Poll;
use std::time::Duration;

/// Concurrent `gpu-read` requests per process. More get 503.
pub const MAX_OPEN: usize = 256;

/// Streams each GPU executor keeps in flight.
const STREAMS: usize = 4;

/// Default bound on page jobs per GPU, queued or running. More get
/// [`Error::Overloaded`].
pub const QUEUE_DEPTH: usize = 128;

/// Idle CUDA events each GPU keeps for fences.
const IDLE_EVENTS: usize = 2 * STREAMS + 4;

/// Shortest and longest nap between fence polls while pages are in flight.
const POLL_MIN: Duration = Duration::from_micros(20);
const POLL_MAX: Duration = Duration::from_micros(100);

/// Plaintext bytes handed to the helper. The page is immutable and its
/// storage is reference counted, so the helper reads it in place; the handle
/// goes back with the answer so the page is released on the I/O thread.
#[derive(Clone)]
pub(crate) struct Plaintext {
    page: VerifiedPage,
    range: Range<usize>,
}

impl AsRef<[u8]> for Plaintext {
    fn as_ref(&self) -> &[u8] {
        self.bytes()
    }
}

impl Plaintext {
    fn bytes(&self) -> &[u8] {
        &self.page.bytes()[self.range.clone()]
    }
}

/// Builds the GPU backend on the coordinator thread.
pub type Loader = Box<dyn FnOnce() -> racer_gpu::Result<racer_gpu::Gpu> + Send>;

/// Counters for GPU reads, for logs and tests.
#[derive(Debug, Default)]
pub struct GpuCounters {
    /// Verified plaintext pages copied from host memory.
    pub plaintext: AtomicU64,

    /// Pages refused because their GPU's executor queue was full.
    pub queue_full: AtomicU64,
}

/// Startup options for [`GpuHelper`].
#[derive(Clone, Copy, Debug)]
pub struct GpuOptions {
    /// Page jobs each GPU executor accepts, queued or running, before
    /// [`Error::Overloaded`]. See [`QUEUE_DEPTH`].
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

/// One page for a request, run by its GPU's executor.
struct WriteTask {
    id: u64,
    offset: u64,
    plaintext: Plaintext,
    reply: oneshot::Sender<(Plaintext, Result<()>)>,
}

/// A message to a GPU executor.
enum Task {
    Adopt {
        id: u64,
        import: Arc<racer_gpu::ImportedAllocation>,
    },
    Write(WriteTask),
    Release {
        id: u64,
        reply: Option<oneshot::Sender<Result<()>>>,
    },
}

/// A GPU executor's inbox, built from crossbeam channels. Page jobs are
/// bounded by `depth`, counted from submission until their answer; control
/// messages are unbounded because each request sends at most two.
struct Queue {
    control: Sender<Task>,
    control_rx: Receiver<Task>,
    writes: Sender<WriteTask>,
    writes_rx: Receiver<WriteTask>,
    wake: Sender<()>,
    wake_rx: Receiver<()>,
    depth: usize,
    pending: AtomicUsize,
    closed: AtomicBool,
}

impl Queue {
    fn new(depth: usize) -> Self {
        let (control, control_rx) = crossbeam_channel::unbounded();
        let (writes, writes_rx) = crossbeam_channel::bounded(depth);
        let (wake, wake_rx) = crossbeam_channel::bounded(1);
        Self {
            control,
            control_rx,
            writes,
            writes_rx,
            wake,
            wake_rx,
            depth,
            pending: AtomicUsize::new(0),
            closed: AtomicBool::new(false),
        }
    }

    /// Wake the executor to poll its fences. Called on CUDA's completion
    /// thread, so it never blocks.
    fn wake(&self) {
        let _ = self.wake.try_send(());
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Queue a control message. [`Error::Unavailable`] once closed.
    fn control(&self, task: Task) -> Result<()> {
        if self.is_closed() {
            return Err(Error::Unavailable);
        }
        self.control.send(task).map_err(|_| Error::Unavailable)?;
        self.wake();
        Ok(())
    }

    /// Queue a page job. [`Error::Overloaded`] when `depth` jobs are already
    /// queued or running, [`Error::Unavailable`] once closed.
    fn write(&self, task: WriteTask) -> Result<()> {
        if self.is_closed() {
            return Err(Error::Unavailable);
        }
        if self.pending.load(Ordering::Acquire) >= self.depth {
            return Err(Error::Overloaded);
        }
        self.pending.fetch_add(1, Ordering::AcqRel);
        match self.writes.try_send(task) {
            Ok(()) => {
                self.wake();
                Ok(())
            }
            Err(TrySendError::Full(_)) => {
                self.pending.fetch_sub(1, Ordering::AcqRel);
                Err(Error::Overloaded)
            }
            Err(TrySendError::Disconnected(_)) => {
                self.pending.fetch_sub(1, Ordering::AcqRel);
                Err(Error::Unavailable)
            }
        }
    }

    /// A page job was answered.
    fn finished(&self) {
        self.pending.fetch_sub(1, Ordering::AcqRel);
    }

    /// Take queued messages. With nothing queued, wait for one: up to `wait`,
    /// or until one arrives or the queue closes when `wait` is `None`. Also
    /// returns whether the queue is closed.
    fn take(&self, wait: Option<Duration>) -> (Vec<Task>, bool) {
        let mut select = crossbeam_channel::Select::new();
        let control = select.recv(&self.control_rx);
        let write = select.recv(&self.writes_rx);
        let wake = select.recv(&self.wake_rx);
        let selected = match wait {
            Some(wait) => select.select_timeout(wait).ok(),
            None => Some(select.select()),
        };
        let mut control_task = None;
        let mut write_task = None;
        if let Some(operation) = selected {
            match operation.index() {
                index if index == control => {
                    control_task = operation.recv(&self.control_rx).ok();
                }
                index if index == write => {
                    write_task = operation.recv(&self.writes_rx).ok();
                }
                index if index == wake => {
                    let _ = operation.recv(&self.wake_rx);
                }
                _ => {}
            }
        }
        // Control messages (adoption) precede page jobs even when both were
        // ready: a write is only valid after its request's import.
        let mut tasks = Vec::new();
        if let Some(task) = control_task {
            tasks.push(task);
        }
        while let Ok(task) = self.control_rx.try_recv() {
            tasks.push(task);
        }
        if let Some(task) = write_task {
            tasks.push(Task::Write(task));
        }
        while let Ok(task) = self.writes_rx.try_recv() {
            tasks.push(Task::Write(task));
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
    open: AtomicUsize,
    leaked: Arc<AtomicU64>,
    shared: Arc<Vec<DeviceShared>>,
    counters: Arc<GpuCounters>,
    owners: Arc<Mutex<HashMap<u64, i32>>>,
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
        let streams = Arc::new(AtomicUsize::new(0));
        let state = HelperState {
            leaked: leaked.clone(),
            counters: counters.clone(),
            queue_depth: options.queue_depth.max(1),
            owners: owners.clone(),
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
            "racer: stage=gpu state=enabled usable={} streams={} queue_depth={}",
            devices.len(),
            STREAMS,
            options.queue_depth.max(1),
        );
        Ok(Some(Arc::new(Self {
            jobs,
            devices,
            next: AtomicU64::new(1),
            open: AtomicUsize::new(0),
            leaked,
            shared: Arc::new(shared),
            counters,
            owners,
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

    /// Page jobs queued or running on GPU `ordinal`'s executor.
    pub fn queued(&self, ordinal: i32) -> usize {
        self.device(ordinal)
            .map_or(0, |device| device.queue.pending.load(Ordering::Relaxed))
    }

    /// Streams the executors hold now.
    pub fn executor_streams(&self) -> usize {
        self.streams.load(Ordering::Relaxed)
    }

    /// Usable GPUs found at startup.
    pub fn devices(&self) -> &[DeviceInfo] {
        &self.devices
    }

    /// GPU resources leaked on purpose after a failed release.
    pub fn leaked(&self) -> u64 {
        self.leaked.load(Ordering::Relaxed)
    }

    /// Requests that currently hold a sink.
    pub fn open_requests(&self) -> usize {
        self.open.load(Ordering::Relaxed)
    }

    fn send(&self, job: Job) -> Result<()> {
        self.jobs.send(job).map_err(|_| Error::Unavailable)
    }

    fn submit(&self, ordinal: i32, task: WriteTask) -> Result<()> {
        let device = self.device(ordinal).ok_or(Error::Internal)?;
        let result = device.queue.write(task);
        if result == Err(Error::Overloaded) {
            self.counters.queue_full.fetch_add(1, Ordering::Relaxed);
        }
        result
    }

    /// Release request `id`: on its executor, behind its pages, or through
    /// the coordinator when its import has not answered yet.
    fn release(&self, id: u64, reply: Option<oneshot::Sender<Result<()>>>) -> Result<()> {
        let owner = self
            .owners
            .lock()
            .ok()
            .and_then(|owners| owners.get(&id).copied());
        match owner.and_then(|ordinal| self.device(ordinal)) {
            Some(device) => device.queue.control(Task::Release { id, reply }),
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

/// The per-worker [`GpuService`].
pub struct GpuClient {
    helper: Arc<GpuHelper>,
}

impl GpuClient {
    pub fn new(helper: Arc<GpuHelper>) -> Self {
        Self { helper }
    }
}

impl GpuService for GpuClient {
    fn open(
        &self,
        descriptor: OwnedFd,
        destination: Destination,
        allocation_size: u64,
        gpu_uuid: Option<[u8; 16]>,
    ) -> Result<Box<dyn DirectSink>> {
        let window = destination.offset..destination.end();
        if window.start >= window.end || window.end > allocation_size {
            return Err(Error::InvalidRequest);
        }
        let open = &self.helper.open;
        if open.fetch_add(1, Ordering::AcqRel) >= MAX_OPEN {
            open.fetch_sub(1, Ordering::AcqRel);
            return Err(Error::Overloaded);
        }
        let mut sink = GpuSink {
            helper: self.helper.clone(),
            id: self.helper.next.fetch_add(1, Ordering::Relaxed),
            window: window.clone(),
            import: None,
            ordinal: None,
            released: false,
        };
        let (reply, answer) = oneshot::channel();
        sink.helper.send(Job::Import {
            id: sink.id,
            fd: descriptor,
            allocation_size,
            window,
            gpu_uuid,
            reply,
        })?;
        sink.import = Some(answer);
        Ok(Box::new(sink))
    }
}

/// One `gpu-read` request's view of its import.
struct GpuSink {
    helper: Arc<GpuHelper>,
    id: u64,
    window: Range<u64>,
    import: Option<oneshot::Receiver<Result<i32>>>,
    ordinal: Option<i32>,
    released: bool,
}

/// Wait for an answer, or stop early when the request is canceled.
async fn answer<T>(receiver: &mut oneshot::Receiver<T>, scope: &RequestScope) -> Result<T> {
    let registration = scope.cancellation.subscribe()?;
    std::future::poll_fn(|cx| {
        registration.register(cx.waker());
        if let Poll::Ready(result) = std::pin::Pin::new(&mut *receiver).poll(cx) {
            return Poll::Ready(result.map_err(|_| Error::Unavailable));
        }
        scope.check()?;
        Poll::Pending
    })
    .await
}

impl GpuSink {
    async fn imported(&mut self, scope: &RequestScope) -> Result<()> {
        if let Some(receiver) = self.import.as_mut() {
            let result = answer(receiver, scope).await?;
            self.import = None;
            self.ordinal = Some(result?);
        }
        Ok(())
    }
}

impl DirectSink for GpuSink {
    fn ready<'a>(&'a mut self, scope: &'a RequestScope) -> Operation<'a, ()> {
        Box::pin(self.imported(scope))
    }

    fn deliver<'a>(
        &'a mut self,
        page: DirectPage<'a>,
        destination_offset: u64,
        scope: &'a RequestScope,
    ) -> Operation<'a, ()> {
        Box::pin(async move {
            let end = destination_offset
                .checked_add(page.len())
                .ok_or(Error::InvalidRange)?;
            if destination_offset < self.window.start || end > self.window.end {
                return Err(Error::InvalidRange);
            }
            self.imported(scope).await?;
            let ordinal = self.ordinal.ok_or(Error::Internal)?;
            let DirectPage::Plaintext(reader) = page else {
                // This backend never asks for sealed pages: the CPU verifies
                // and decrypts them before delivery.
                return Err(Error::Internal);
            };
            let slice = reader.slice();
            let start = slice.offset as usize;
            let plaintext = Plaintext {
                page: reader.page().clone(),
                range: start..start + slice.length as usize,
            };
            let (reply, mut receiver) = oneshot::channel();
            self.helper.submit(
                ordinal,
                WriteTask {
                    id: self.id,
                    offset: destination_offset,
                    plaintext,
                    reply,
                },
            )?;
            let (plaintext, result) = answer(&mut receiver, scope).await?;
            drop(plaintext);
            result
        })
    }

    fn finish<'a>(&'a mut self, scope: &'a RequestScope) -> Operation<'a, ()> {
        Box::pin(async move {
            if self.released {
                return Ok(());
            }
            let (reply, mut receiver) = oneshot::channel();
            self.helper.release(self.id, Some(reply))?;
            self.released = true;
            answer(&mut receiver, scope).await?
        })
    }
}

impl Drop for GpuSink {
    fn drop(&mut self) {
        if !self.released {
            let _ = self.helper.release(self.id, None);
        }
        self.helper.open.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Shared handles the GPU threads start with.
struct HelperState {
    leaked: Arc<AtomicU64>,
    counters: Arc<GpuCounters>,
    queue_depth: usize,
    owners: Arc<Mutex<HashMap<u64, i32>>>,
    streams: Arc<AtomicUsize>,
}

/// One GPU, shared by the coordinator and every executor.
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
        waiting: std::collections::VecDeque::new(),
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

/// Map a GPU error on a write to a request error.
fn gpu_error(error: racer_gpu::Error) -> Error {
    match error {
        racer_gpu::Error::InvalidRange => Error::InvalidRange,
        _ => Error::Unavailable,
    }
}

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
    busy: bool,
    release: Option<Option<oneshot::Sender<Result<()>>>>,
}

/// One stream of an executor and the page running on it.
#[derive(Default)]
struct Lane {
    stream: Option<racer_gpu::Stream>,
    pinned: Option<Option<racer_gpu::PinnedBuffer>>,
    running: Option<Running>,
}

/// A page whose GPU work is queued on a lane.
struct Running {
    task: WriteTask,
    /// Kept until the stream is synchronized; read only by `Drop`.
    #[allow(dead_code)]
    import: Arc<racer_gpu::ImportedAllocation>,
    fence: Option<racer_gpu::Fence>,
}

/// Runs one GPU's page jobs: up to [`STREAMS`] at once, each on its own
/// stream, and completes them by polling fences.
struct Executor {
    engine: Arc<Engine>,
    device: Arc<Device>,
    lanes: Vec<Lane>,
    waiting: std::collections::VecDeque<WriteTask>,
    requests: HashMap<u64, Owned>,
}

impl Executor {
    fn run(mut self) {
        let _thread = self.engine.gpu.enter_thread();
        let mut nap = POLL_MIN;
        loop {
            let running = self.lanes.iter().any(|lane| lane.running.is_some());
            let wait = (running || !self.waiting.is_empty()).then_some(nap);
            let (tasks, closed) = self.device.queue.take(wait);
            let arrived = !tasks.is_empty();
            for task in tasks {
                self.accept(task);
            }
            let completed = self.poll();
            self.dispatch();
            let running = self.lanes.iter().any(|lane| lane.running.is_some());
            if closed && !running && self.waiting.is_empty() {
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

    fn accept(&mut self, task: Task) {
        match task {
            Task::Adopt { id, import } => {
                self.requests.insert(
                    id,
                    Owned {
                        import,
                        busy: false,
                        release: None,
                    },
                );
            }
            Task::Write(task) => self.waiting.push_back(task),
            Task::Release { id, reply } => {
                let pending = self.waiting.iter().any(|task| task.id == id);
                match self.requests.get_mut(&id) {
                    Some(owned) if owned.busy || pending => owned.release = Some(reply),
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

    /// Drop request `id`'s import and answer `reply`.
    fn release(&mut self, id: u64, reply: Option<oneshot::Sender<Result<()>>>) {
        if let Ok(mut owners) = self.engine.state.owners.lock() {
            owners.remove(&id);
        }
        let before = self.engine.gpu.leaked();
        drop(self.requests.remove(&id));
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

    /// Advance every running page whose fence completed.
    fn poll(&mut self) -> bool {
        let mut completed = false;
        for index in 0..self.lanes.len() {
            let Some(running) = self.lanes[index].running.as_ref() else {
                continue;
            };
            let Some(fence) = running.fence.as_ref() else {
                continue;
            };
            match fence.poll() {
                Ok(false) => {}
                Ok(true) => {
                    completed = true;
                    let running = self.lanes[index].running.take().expect("running");
                    self.engine
                        .state
                        .counters
                        .plaintext
                        .fetch_add(1, Ordering::Relaxed);
                    self.answer(running.task, Ok(()));
                }
                Err(error) => {
                    completed = true;
                    let running = self.lanes[index].running.take().expect("running");
                    eprintln!(
                        "racer: stage=gpu ordinal={} state=page-failed reason={error}",
                        self.device.ordinal
                    );
                    self.fail(index, running, Error::Unavailable);
                }
            }
        }
        completed
    }

    /// Answer `task`, then run a release that waited for it.
    fn answer(&mut self, task: WriteTask, result: Result<()>) {
        let WriteTask {
            id,
            plaintext,
            reply,
            ..
        } = task;
        self.device.queue.finished();
        let _ = reply.send((plaintext, result));
        let pending = self.waiting.iter().any(|task| task.id == id);
        if let Some(owned) = self.requests.get_mut(&id) {
            owned.busy = false;
            if !pending && let Some(reply) = owned.release.take() {
                self.release(id, reply);
            }
        }
    }

    /// Fail a page after some of its work may have been queued on lane
    /// `index`. The stream is synchronized first so nothing queued still
    /// writes the import. If that fails, the stream is leaked, which keeps
    /// the import mapped.
    fn fail(&mut self, index: usize, running: Running, error: Error) {
        let lane = &mut self.lanes[index];
        let fenced = lane
            .stream
            .as_ref()
            .is_none_or(|stream| stream.synchronize().is_ok());
        if !fenced && let Some(stream) = lane.stream.take() {
            std::mem::forget(stream);
        }
        self.engine.note_leaks();
        self.answer(running.task, Err(error));
    }

    /// Start waiting pages on idle lanes, in arrival order.
    fn dispatch(&mut self) {
        let mut position = 0;
        while position < self.waiting.len() {
            let Some(index) = self.lanes.iter().position(|lane| lane.running.is_none()) else {
                return;
            };
            let task = &self.waiting[position];
            if self.requests.get(&task.id).is_some_and(|owned| owned.busy) {
                position += 1;
                continue;
            }
            let task = self.waiting.remove(position).expect("present");
            self.begin(index, task);
        }
    }

    /// Queue `task` on lane `index`.
    fn begin(&mut self, index: usize, task: WriteTask) {
        let Some(owned) = self.requests.get_mut(&task.id) else {
            self.answer(task, Err(Error::Internal));
            return;
        };
        owned.busy = true;
        let import = owned.import.clone();
        if self.lanes[index].stream.is_none() {
            match self.device.context.stream() {
                Ok(stream) => {
                    self.engine.state.streams.fetch_add(1, Ordering::Relaxed);
                    self.lanes[index].stream = Some(stream);
                }
                Err(error) => {
                    self.answer(task, Err(gpu_error(error)));
                    return;
                }
            }
        }
        match self.queue_plaintext(index, &task, &import) {
            Ok(fence) => {
                self.lanes[index].running = Some(Running {
                    task,
                    import,
                    fence: Some(fence),
                });
            }
            Err(error) => {
                let running = Running {
                    task,
                    import,
                    fence: None,
                };
                self.fail(index, running, error);
            }
        }
    }

    /// Fence the work queued so far on `stream`, and ask CUDA to wake this
    /// executor when it completes.
    fn fence(&self, stream: &racer_gpu::Stream) -> Result<racer_gpu::Fence> {
        let fence = stream.fence_in(&self.device.events).map_err(gpu_error)?;
        let queue = self.device.queue.clone();
        let _ = stream.on_complete(Box::new(move || queue.wake()));
        Ok(fence)
    }

    /// Lane `index`'s pinned slot holding a copy of `bytes`, or `None` to
    /// copy from pageable memory instead.
    fn pinned_for(&mut self, index: usize, bytes: &[u8]) -> Option<racer_gpu::PinnedBuffer> {
        let pinned = self.pinned_slot(index)?;
        pinned.write(0, bytes).ok()?;
        Some(pinned)
    }

    fn pinned_slot(&mut self, index: usize) -> Option<racer_gpu::PinnedBuffer> {
        let lane = &mut self.lanes[index];
        if lane.pinned.is_none() {
            let ordinal = self.device.ordinal;
            let slot = self.device.context.pinned(PAGE_BYTES).map_err(|error| {
                eprintln!("racer: stage=gpu ordinal={ordinal} state=pinned-failed reason={error}");
            });
            lane.pinned = Some(slot.ok());
        }
        lane.pinned.clone().flatten()
    }

    fn queue_plaintext(
        &mut self,
        index: usize,
        task: &WriteTask,
        import: &racer_gpu::ImportedAllocation,
    ) -> Result<racer_gpu::Fence> {
        let pinned = self.pinned_for(index, task.plaintext.bytes());
        let stream = self.lanes[index].stream.as_ref().ok_or(Error::Internal)?;
        let destination = racer_gpu::Destination::Import(import);
        let length = task.plaintext.bytes().len() as u64;
        match &pinned {
            Some(pinned) => stream.copy_from_pinned(destination, task.offset, pinned, 0, length),
            None => stream.copy_from_host(destination, task.offset, task.plaintext.clone()),
        }
        .map_err(gpu_error)?;
        self.fence(stream)
    }

    /// Release everything once the queue closed and every page answered.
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

    /// Verified plaintext for a copy test.
    #[allow(dead_code)]
    pub(crate) fn plaintext(bytes: &[u8]) -> Plaintext {
        use crate::model::{CacheKey, ObjectVersion, PageId, PageNumber, StrongEtag};
        use racer_wire::control::CacheId;
        let admission = flow_control::Quotas::new(crate::admission::AdmissionPolicy::new(
            crate::test_support::cluster::config(false).limits,
        ));
        let page = PageId {
            version: ObjectVersion {
                object: crate::model::ObjectId {
                    cache: CacheId("cache".into()),
                    key: CacheKey([0; 32]),
                },
                etag: StrongEtag::test_value("v1"),
            },
            number: PageNumber(0),
        };
        let page = VerifiedPage {
            inner: Arc::new(crate::memory::VerifiedBytes {
                page,
                storage: crate::memory::fixture_plaintext(&admission, None, bytes),
            }),
        };
        Plaintext {
            page,
            range: 0..bytes.len(),
        }
    }

    /// Import `fd` on GPU `ordinal` as request `id`, copy `bytes` to `at`,
    /// and wait. Returns the copy result.
    #[allow(dead_code)]
    pub(crate) fn write_bytes(
        helper: &GpuHelper,
        id: u64,
        ordinal: i32,
        fd: OwnedFd,
        size: u64,
        at: u64,
        bytes: &[u8],
    ) -> Result<()> {
        let (reply, answer) = oneshot::channel();
        helper
            .send(Job::Import {
                id,
                fd,
                allocation_size: size,
                window: 0..size,
                gpu_uuid: None,
                reply,
            })
            .unwrap();
        assert_eq!(
            futures::executor::block_on(answer).unwrap(),
            Ok(ordinal),
            "import"
        );
        let (reply, answer) = oneshot::channel();
        helper.submit(
            ordinal,
            WriteTask {
                id,
                offset: at,
                plaintext: plaintext(bytes),
                reply,
            },
        )?;
        futures::executor::block_on(answer).unwrap().1
    }

    /// Import a fresh allocation on GPU `ordinal` as request `id`.
    pub(crate) fn import(helper: &GpuHelper, id: u64, ordinal: i32) -> OwnedFd {
        let size = racer_gpu::simulation::GRANULARITY;
        let fd = helper.run(move || simulation().allocate(ordinal, size));
        let (reply, answer) = oneshot::channel();
        helper
            .send(Job::Import {
                id,
                fd: fd.try_clone().unwrap(),
                allocation_size: size,
                window: 0..size,
                gpu_uuid: None,
                reply,
            })
            .unwrap();
        assert_eq!(futures::executor::block_on(answer).unwrap(), Ok(ordinal));
        fd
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
    fn queue_wake_ends_a_poll_nap_early() {
        let queue = Arc::new(Queue::new(1));
        let waker = queue.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            waker.wake();
        });
        let started = std::time::Instant::now();
        let (tasks, closed) = queue.take(Some(Duration::from_secs(30)));
        handle.join().unwrap();
        assert!(tasks.is_empty() && !closed);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn fence_poll_nap_is_bounded() {
        assert!(POLL_MIN <= POLL_MAX);
        assert!(POLL_MAX <= Duration::from_micros(100));
    }

    #[test]
    fn helper_reports_devices_and_no_decryption() {
        let helper = helper(&[None, Some(1)]);
        assert_eq!(helper.devices().len(), 2);
        assert_eq!(helper.devices()[1].numa_node, Some(1));
        assert_eq!(helper.counters().plaintext.load(Ordering::Relaxed), 0);
        assert!(helper.leaked() == 0);
    }

    #[test]
    fn full_queue_is_overloaded() {
        let queue = Arc::new(Queue::new(1));
        let (jobs, _receiver) = crossbeam_channel::unbounded();
        let helper = GpuHelper {
            jobs,
            devices: Vec::new(),
            next: AtomicU64::new(1),
            open: AtomicUsize::new(0),
            leaked: Arc::new(AtomicU64::new(0)),
            shared: Arc::new(vec![DeviceShared {
                ordinal: 0,
                queue: queue.clone(),
            }]),
            counters: Arc::new(GpuCounters::default()),
            owners: Arc::new(Mutex::new(HashMap::new())),
            streams: Arc::new(AtomicUsize::new(0)),
        };
        let (reply, _answer) = oneshot::channel();
        queue
            .write(WriteTask {
                id: 1,
                offset: 0,
                plaintext: plaintext(&[7; 4096]),
                reply,
            })
            .unwrap();
        let (reply, _answer) = oneshot::channel();
        assert_eq!(
            helper.submit(
                0,
                WriteTask {
                    id: 2,
                    offset: 0,
                    plaintext: plaintext(&[8; 4096]),
                    reply,
                },
            ),
            Err(Error::Overloaded)
        );
        assert_eq!(helper.counters().queue_full.load(Ordering::Relaxed), 1);
        assert_eq!(helper.queued(0), 1);
    }

    #[test]
    fn shutdown_drains_running_pages() {
        let helper = helper(&[None]);
        let fd = import(&helper, 1, 0);
        let plaintext = plaintext(&vec![9; 5000]);
        let (reply, answer) = oneshot::channel();
        let ordinal = helper.devices()[0].ordinal;
        helper
            .submit(
                ordinal,
                WriteTask {
                    id: 1,
                    offset: 0,
                    plaintext,
                    reply,
                },
            )
            .unwrap();
        drop(helper);
        assert_eq!(futures::executor::block_on(answer).unwrap().1, Ok(()));
        assert_eq!(
            racer_gpu::simulation::read_allocation(&fd, 0, 5000),
            vec![9; 5000]
        );
    }
}
