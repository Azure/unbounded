//! Fake GPUs for tests. No CUDA, driver or hardware needed.
//!
//! The simulation implements the same small backend table as the native
//! CUDA backend. Client allocations are memfds, so device-to-device copies
//! move real bytes and tests can check them. Copies run when queued unless
//! the simulation is paused, which holds every copy, fence and completion
//! callback until it resumes. One-shot faults and a call trace keep failure
//! paths testable.
//!
//! 1. Create a [`Simulation`] with [`SimDevice`]s and [`Simulation::enter`] it.
//! 2. [`crate::Gpu::load`] now uses it.
//! 3. Script one-shot failures with [`Simulation::fault`], and which GPUs can
//!    read each other's memory with [`Simulation::set_peer_access`].
//! 4. Hold queued work with [`Simulation::pause`] and finish it with
//!    [`Simulation::resume`].
//! 5. Check live resources with [`Simulation::live`], and that nothing was
//!    unmapped under queued work with [`Simulation::violations`].

use crate::ffi::{self, Api, Out, RawDevice, code, flag};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, VecDeque},
    ffi::{c_int, c_void},
    fs::File,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::fs::{FileExt, MetadataExt},
    },
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

/// Granularity imports must be a multiple of. Real GPUs use 2 MiB; smaller
/// here keeps tests light.
pub const GRANULARITY: u64 = 64 << 10;

thread_local! {
    static CURRENT: RefCell<Option<Simulation>> = const { RefCell::new(None) };
}

/// One simulated GPU.
#[derive(Clone, Debug)]
pub struct SimDevice {
    /// GPU UUID.
    pub uuid: [u8; 16],

    /// Lowercase PCI address.
    pub pci_bus_id: String,

    /// NUMA node, if known.
    pub numa_node: Option<u32>,

    /// Raw `CUcomputemode`.
    pub compute_mode: i32,

    /// `flag::*` bits.
    pub flags: u32,

    /// Device memory.
    pub total_memory: u64,
}

impl SimDevice {
    /// A usable GPU with every capability this crate uses.
    pub fn new(index: u8) -> Self {
        Self {
            uuid: [index; 16],
            pci_bus_id: format!("0000:{:02x}:00.0", 0x10 + index),
            numa_node: Some(index as u32 % 2),
            compute_mode: 0,
            flags: flag::VMM | flag::POSIX_FD,
            total_memory: 80 << 30,
        }
    }
}

/// A backend function. Used in traces and to target faults.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Operation {
    Init,
    Discover,
    Context,
    ContextFree,
    Stream,
    StreamSync,
    StreamFree,
    Import,
    ImportFree,
    ImportGrant,
    PeerAccess,
    CopyD2d,
    Event,
    EventFree,
    EventRecord,
    EventQuery,
    EventSync,
    LaunchHost,
}

/// One call in the trace.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Event {
    /// The function.
    pub operation: Operation,

    /// The handle it acted on or created, 0 if none.
    pub handle: usize,

    /// Its result code.
    pub result: i64,
}

/// Count of live resources of each kind.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Live {
    pub contexts: usize,
    pub streams: usize,
    pub imports: usize,
    pub events: usize,
    /// Copies queued while paused and not yet run.
    pub queued_copies: usize,
}

/// A simulated set of GPUs, shared by clones. Deterministic.
#[derive(Clone)]
pub struct Simulation {
    world: Arc<Mutex<World>>,
}

/// Scope guard from [`Simulation::enter`]. Restores the previous one on drop.
pub struct Environment {
    previous: Option<Simulation>,
}

impl Drop for Environment {
    fn drop(&mut self) {
        CURRENT.with(|current| *current.borrow_mut() = self.previous.take());
    }
}

struct SimContext {
    ordinal: i32,
}

struct SimStream {
    context: usize,
}

struct SimImport {
    /// The GPU the allocation lives on.
    owner: i32,
    size: u64,
    /// The simulation's own descriptor for the allocation's bytes.
    file: File,
    /// Other GPUs granted read access.
    readers: BTreeSet<i32>,
}

/// A copy queued while paused.
struct QueuedCopy {
    destination: usize,
    destination_offset: u64,
    source: usize,
    source_offset: u64,
    length: u64,
}

/// A completion callback queued while paused.
struct QueuedCallback {
    callback: ffi::HostFn,
    data: usize,
}

#[derive(Default)]
struct World {
    devices: Vec<SimDevice>,
    next: usize,
    contexts: BTreeMap<usize, SimContext>,
    streams: BTreeMap<usize, SimStream>,
    imports: BTreeMap<usize, SimImport>,
    events: BTreeMap<usize, ()>,
    allocations: BTreeMap<(u64, u64), i32>,
    faults: BTreeMap<Operation, VecDeque<c_int>>,
    /// `(reader, owner)` pairs whose peer access is off.
    no_peer_access: BTreeSet<(i32, i32)>,
    paused: bool,
    queued_copies: Vec<QueuedCopy>,
    queued_callbacks: Vec<QueuedCallback>,
    violations: u64,
    trace: Vec<Event>,
}

impl World {
    fn peer_access(&self, reader: i32, owner: i32) -> bool {
        reader == owner || !self.no_peer_access.contains(&(reader, owner))
    }

    /// Run one copy now. Fails if an import is gone or the I/O fails.
    fn run_copy(&self, copy: &QueuedCopy) -> c_int {
        let (Some(destination), Some(source)) = (
            self.imports.get(&copy.destination),
            self.imports.get(&copy.source),
        ) else {
            return code::EINVAL;
        };
        let mut bytes = vec![0; copy.length as usize];
        let copied = source
            .file
            .read_exact_at(&mut bytes, copy.source_offset)
            .and_then(|()| {
                destination
                    .file
                    .write_all_at(&bytes, copy.destination_offset)
            });
        match copied {
            Ok(()) => code::OK,
            Err(_) => code::EUNAVAILABLE,
        }
    }
}

impl Simulation {
    /// A simulation with these GPUs.
    pub fn new(devices: Vec<SimDevice>) -> Self {
        Self {
            world: Arc::new(Mutex::new(World {
                devices,
                ..World::default()
            })),
        }
    }

    /// Make this simulation current on the calling thread.
    pub fn enter(&self) -> Environment {
        let previous = CURRENT.with(|current| current.borrow_mut().replace(self.clone()));
        Environment { previous }
    }

    /// Allocate `size` bytes of exportable memory on GPU `ordinal`, as a
    /// client would, and return its shareable fd.
    pub fn allocate(&self, ordinal: i32, size: u64) -> OwnedFd {
        let mut world = self.lock();
        assert!(ordinal >= 0 && (ordinal as usize) < world.devices.len());
        let fd = unsafe { libc::memfd_create(c"racer-gpu-sim".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(fd >= 0);
        let file = unsafe { File::from_raw_fd(fd) };
        file.set_len(size).unwrap();
        let metadata = file.metadata().unwrap();
        world
            .allocations
            .insert((metadata.dev(), metadata.ino()), ordinal);
        file.into()
    }

    /// Queue a one-shot failure for `operation`.
    pub fn fault(&self, operation: Operation, code: c_int) {
        self.lock()
            .faults
            .entry(operation)
            .or_default()
            .push_back(code);
    }

    /// Allow or deny GPU `reader` reading memory that lives on GPU `owner`.
    /// Every pair is allowed by default.
    pub fn set_peer_access(&self, reader: i32, owner: i32, allowed: bool) {
        let mut world = self.lock();
        if allowed {
            world.no_peer_access.remove(&(reader, owner));
        } else {
            world.no_peer_access.insert((reader, owner));
        }
    }

    /// Hold queued work: copies wait, fences report busy, synchronizing
    /// waits, and completion callbacks wait, until [`Self::resume`].
    pub fn pause(&self) {
        self.lock().paused = true;
    }

    /// Run every held copy in order, then every held completion callback.
    pub fn resume(&self) {
        let callbacks = {
            let mut world = self.lock();
            world.paused = false;
            for copy in std::mem::take(&mut world.queued_copies) {
                let _ = world.run_copy(&copy);
            }
            std::mem::take(&mut world.queued_callbacks)
        };
        for queued in callbacks {
            // SAFETY: the backend contract lets the callback run on any
            // thread once the work before it completed.
            unsafe { (queued.callback)(queued.data as *mut c_void) };
        }
    }

    /// Imports freed while a copy that uses them was still queued. A real
    /// GPU would fault on such a copy; tests expect zero.
    pub fn violations(&self) -> u64 {
        self.lock().violations
    }

    /// Calls made so far.
    pub fn trace(&self) -> Vec<Event> {
        self.lock().trace.clone()
    }

    /// Live resource counts.
    pub fn live(&self) -> Live {
        let world = self.lock();
        Live {
            contexts: world.contexts.len(),
            streams: world.streams.len(),
            imports: world.imports.len(),
            events: world.events.len(),
            queued_copies: world.queued_copies.len(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, World> {
        self.world
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// The simulation entered on this thread, if any.
pub(crate) fn current() -> Option<Simulation> {
    CURRENT.with(|current| current.borrow().clone())
}

fn lock() -> MutexGuard<'static, World> {
    // The table is only called while the backend's simulation is current on
    // this thread. The thread-local keeps the world alive for the whole call.
    let world = CURRENT.with(|current| {
        let borrow = current.borrow();
        let simulation = borrow
            .as_ref()
            .expect("simulation backend used outside its scope");
        &*simulation.world as *const Mutex<World>
    });
    // SAFETY: `CURRENT` owns an `Arc<Mutex<World>>`, so the mutex stays at a
    // stable address and cannot be dropped while this thread is inside the
    // entered scope.
    unsafe { &*world }
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn record(world: &mut World, operation: Operation, handle: usize, result: c_int) -> c_int {
    world.trace.push(Event {
        operation,
        handle,
        result: result as i64,
    });
    result
}

fn fault(world: &mut World, operation: Operation, handle: usize) -> Option<c_int> {
    let code = world.faults.get_mut(&operation)?.pop_front()?;
    Some(record(world, operation, handle, code))
}

fn id(world: &mut World) -> usize {
    world.next += 1;
    world.next
}

/// Wait until queued work may complete, as a synchronizing call does on a
/// real GPU while it is busy.
fn wait_unpaused(mut world: MutexGuard<'static, World>) -> MutexGuard<'static, World> {
    while world.paused {
        drop(world);
        std::thread::sleep(Duration::from_millis(1));
        world = lock();
    }
    world
}

unsafe extern "C" fn init() -> c_int {
    let mut world = lock();
    record(&mut world, Operation::Init, 0, code::OK)
}

unsafe extern "C" fn last_driver_error() -> i32 {
    0
}

unsafe extern "C" fn discover(out: *mut RawDevice, capacity: u32) -> c_int {
    let mut world = lock();
    let devices = world.devices.clone();
    let count = devices.len();
    for (index, device) in devices.iter().enumerate() {
        if index as u32 >= capacity {
            break;
        }
        let mut raw = RawDevice {
            ordinal: index as i32,
            ..RawDevice::default()
        };
        raw.uuid = device.uuid;
        let bytes = device.pci_bus_id.as_bytes();
        raw.pci_bus_id[..bytes.len()].copy_from_slice(bytes);
        raw.numa_node = device.numa_node.map_or(-1, |node| node as i32);
        raw.compute_mode = device.compute_mode;
        raw.flags = device.flags;
        raw.total_memory = device.total_memory;
        unsafe { *out.add(index) = raw };
    }
    record(&mut world, Operation::Discover, 0, count as c_int)
}

unsafe extern "C" fn context(ordinal: i32, out: Out) -> c_int {
    let mut world = lock();
    if let Some(code) = fault(&mut world, Operation::Context, ordinal as usize) {
        return code;
    }
    if ordinal < 0 || ordinal as usize >= world.devices.len() {
        return record(&mut world, Operation::Context, 0, code::EDEVICE);
    }
    let handle = id(&mut world);
    world.contexts.insert(handle, SimContext { ordinal });
    unsafe { *out = handle as *mut c_void };
    record(&mut world, Operation::Context, handle, code::OK)
}

unsafe extern "C" fn context_free(context: *mut c_void) -> c_int {
    let mut world = lock();
    let handle = context as usize;
    if let Some(code) = fault(&mut world, Operation::ContextFree, handle) {
        return code;
    }
    if world.contexts.remove(&handle).is_none() {
        return record(&mut world, Operation::ContextFree, handle, code::EINVAL);
    }
    record(&mut world, Operation::ContextFree, handle, code::OK)
}

unsafe extern "C" fn stream(context: *mut c_void, out: Out) -> c_int {
    let mut world = lock();
    if let Some(code) = fault(&mut world, Operation::Stream, context as usize) {
        return code;
    }
    if !world.contexts.contains_key(&(context as usize)) {
        return record(&mut world, Operation::Stream, 0, code::EINVAL);
    }
    let handle = id(&mut world);
    world.streams.insert(
        handle,
        SimStream {
            context: context as usize,
        },
    );
    unsafe { *out = handle as *mut c_void };
    record(&mut world, Operation::Stream, handle, code::OK)
}

unsafe extern "C" fn stream_sync(stream: *mut c_void) -> c_int {
    let mut world = lock();
    let handle = stream as usize;
    if let Some(code) = fault(&mut world, Operation::StreamSync, handle) {
        return code;
    }
    let mut world = wait_unpaused(world);
    let result = if world.streams.contains_key(&handle) {
        code::OK
    } else {
        code::EINVAL
    };
    record(&mut world, Operation::StreamSync, handle, result)
}

unsafe extern "C" fn stream_free(stream: *mut c_void) -> c_int {
    let mut world = lock();
    let handle = stream as usize;
    if let Some(code) = fault(&mut world, Operation::StreamFree, handle) {
        return code;
    }
    let mut world = wait_unpaused(world);
    let result = if world.streams.remove(&handle).is_some() {
        code::OK
    } else {
        code::EINVAL
    };
    record(&mut world, Operation::StreamFree, handle, result)
}

unsafe extern "C" fn import(context: *mut c_void, fd: c_int, size: u64, out: Out) -> c_int {
    let mut world = lock();
    if let Some(code) = fault(&mut world, Operation::Import, fd as usize) {
        return code;
    }
    let Some(sim_context) = world.contexts.get(&(context as usize)) else {
        return record(&mut world, Operation::Import, 0, code::EINVAL);
    };
    let ordinal = sim_context.ordinal;
    if fd < 0 || size == 0 || !size.is_multiple_of(GRANULARITY) {
        return record(&mut world, Operation::Import, 0, code::EINVAL);
    }
    // The simulated GPU keeps its own descriptor for the allocation's bytes;
    // the caller closes `fd`, as with the driver.
    let duplicate = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if duplicate < 0 {
        return record(&mut world, Operation::Import, 0, code::EUNAVAILABLE);
    }
    let file = unsafe { File::from_raw_fd(duplicate) };
    let Ok(metadata) = file.metadata() else {
        return record(&mut world, Operation::Import, 0, code::EINVAL);
    };
    if metadata.len() < size {
        return record(&mut world, Operation::Import, 0, code::EINVAL);
    }
    // The driver rejects a descriptor that is not an exported allocation.
    let Some(owner) = world
        .allocations
        .get(&(metadata.dev(), metadata.ino()))
        .copied()
    else {
        return record(&mut world, Operation::Import, 0, code::EINVAL);
    };
    if owner != ordinal {
        return record(&mut world, Operation::Import, 0, code::EDEVICE);
    }
    let handle = id(&mut world);
    world.imports.insert(
        handle,
        SimImport {
            owner: ordinal,
            size,
            file,
            readers: BTreeSet::new(),
        },
    );
    unsafe { *out = handle as *mut c_void };
    record(&mut world, Operation::Import, handle, code::OK)
}

unsafe extern "C" fn import_free(import: *mut c_void) -> c_int {
    let mut world = lock();
    let handle = import as usize;
    if let Some(code) = fault(&mut world, Operation::ImportFree, handle) {
        return code;
    }
    let result = if world.imports.remove(&handle).is_some() {
        code::OK
    } else {
        code::EINVAL
    };
    let in_use = world
        .queued_copies
        .iter()
        .filter(|copy| copy.destination == handle || copy.source == handle)
        .count();
    world.violations += in_use as u64;
    record(&mut world, Operation::ImportFree, handle, result)
}

unsafe extern "C" fn import_grant(import: *mut c_void, reader: *mut c_void) -> c_int {
    let mut world = lock();
    let handle = import as usize;
    if let Some(code) = fault(&mut world, Operation::ImportGrant, handle) {
        return code;
    }
    let Some(reader) = world.contexts.get(&(reader as usize)).map(|c| c.ordinal) else {
        return record(&mut world, Operation::ImportGrant, handle, code::EINVAL);
    };
    let Some(owner) = world.imports.get(&handle).map(|import| import.owner) else {
        return record(&mut world, Operation::ImportGrant, handle, code::EINVAL);
    };
    if !world.peer_access(reader, owner) {
        return record(&mut world, Operation::ImportGrant, handle, code::EDEVICE);
    }
    if reader != owner
        && let Some(import) = world.imports.get_mut(&handle)
    {
        import.readers.insert(reader);
    }
    record(&mut world, Operation::ImportGrant, handle, code::OK)
}

unsafe extern "C" fn peer_access(
    context: *mut c_void,
    peer: *mut c_void,
    out: *mut c_int,
) -> c_int {
    let mut world = lock();
    let handle = context as usize;
    if let Some(code) = fault(&mut world, Operation::PeerAccess, handle) {
        return code;
    }
    let ordinal = |handle: *mut c_void| world.contexts.get(&(handle as usize)).map(|c| c.ordinal);
    let (Some(reader), Some(owner)) = (ordinal(context), ordinal(peer)) else {
        return record(&mut world, Operation::PeerAccess, handle, code::EINVAL);
    };
    if out.is_null() {
        return record(&mut world, Operation::PeerAccess, handle, code::EINVAL);
    }
    unsafe { *out = c_int::from(world.peer_access(reader, owner)) };
    record(&mut world, Operation::PeerAccess, handle, code::OK)
}

unsafe extern "C" fn copy_d2d(
    stream: *mut c_void,
    destination: *mut c_void,
    destination_offset: u64,
    source: *mut c_void,
    source_offset: u64,
    length: u64,
) -> c_int {
    let mut world = lock();
    let handle = destination as usize;
    if let Some(code) = fault(&mut world, Operation::CopyD2d, handle) {
        return code;
    }
    let ordinal = world
        .streams
        .get(&(stream as usize))
        .and_then(|stream| world.contexts.get(&stream.context))
        .map(|context| context.ordinal);
    let (Some(ordinal), Some(to), Some(from)) = (
        ordinal,
        world.imports.get(&handle),
        world.imports.get(&(source as usize)),
    ) else {
        return record(&mut world, Operation::CopyD2d, handle, code::EINVAL);
    };
    // A real GPU faults on memory it may not access; report it instead.
    if to.owner != ordinal || (from.owner != ordinal && !from.readers.contains(&ordinal)) {
        return record(&mut world, Operation::CopyD2d, handle, code::EDEVICE);
    }
    let inside = |size: u64, offset: u64| length != 0 && offset <= size && length <= size - offset;
    if !inside(to.size, destination_offset) || !inside(from.size, source_offset) {
        return record(&mut world, Operation::CopyD2d, handle, code::ERANGE);
    }
    let copy = QueuedCopy {
        destination: handle,
        destination_offset,
        source: source as usize,
        source_offset,
        length,
    };
    let result = if world.paused {
        world.queued_copies.push(copy);
        code::OK
    } else {
        world.run_copy(&copy)
    };
    record(&mut world, Operation::CopyD2d, handle, result)
}

unsafe extern "C" fn event(context: *mut c_void, out: Out) -> c_int {
    let mut world = lock();
    if let Some(code) = fault(&mut world, Operation::Event, context as usize) {
        return code;
    }
    if !world.contexts.contains_key(&(context as usize)) {
        return record(&mut world, Operation::Event, 0, code::EINVAL);
    }
    let handle = id(&mut world);
    world.events.insert(handle, ());
    unsafe { *out = handle as *mut c_void };
    record(&mut world, Operation::Event, handle, code::OK)
}

unsafe extern "C" fn event_free(event: *mut c_void) -> c_int {
    let mut world = lock();
    let handle = event as usize;
    if let Some(code) = fault(&mut world, Operation::EventFree, handle) {
        return code;
    }
    let mut world = wait_unpaused(world);
    let result = if world.events.remove(&handle).is_some() {
        code::OK
    } else {
        code::EINVAL
    };
    record(&mut world, Operation::EventFree, handle, result)
}

unsafe extern "C" fn event_record(event: *mut c_void, stream: *mut c_void) -> c_int {
    let mut world = lock();
    if let Some(code) = fault(&mut world, Operation::EventRecord, event as usize) {
        return code;
    }
    let result = if world.events.contains_key(&(event as usize))
        && world.streams.contains_key(&(stream as usize))
    {
        code::OK
    } else {
        code::EINVAL
    };
    record(&mut world, Operation::EventRecord, event as usize, result)
}

unsafe extern "C" fn event_query(event: *mut c_void) -> c_int {
    let mut world = lock();
    let handle = event as usize;
    if let Some(code) = fault(&mut world, Operation::EventQuery, handle) {
        return code;
    }
    let result = if world.paused && world.events.contains_key(&handle) {
        code::EBUSY
    } else if world.events.contains_key(&handle) {
        code::OK
    } else {
        code::EINVAL
    };
    record(&mut world, Operation::EventQuery, handle, result)
}

unsafe extern "C" fn event_sync(event: *mut c_void) -> c_int {
    let mut world = lock();
    let handle = event as usize;
    if let Some(code) = fault(&mut world, Operation::EventSync, handle) {
        return code;
    }
    let mut world = wait_unpaused(world);
    let result = if world.events.contains_key(&handle) {
        code::OK
    } else {
        code::EINVAL
    };
    record(&mut world, Operation::EventSync, handle, result)
}

unsafe extern "C" fn launch_host(
    stream: *mut c_void,
    callback: ffi::HostFn,
    data: *mut c_void,
) -> c_int {
    let mut world = lock();
    if let Some(code) = fault(&mut world, Operation::LaunchHost, stream as usize) {
        return code;
    }
    if !world.streams.contains_key(&(stream as usize)) {
        return record(&mut world, Operation::LaunchHost, 0, code::EINVAL);
    }
    if world.paused {
        world.queued_callbacks.push(QueuedCallback {
            callback,
            data: data as usize,
        });
        return record(&mut world, Operation::LaunchHost, stream as usize, code::OK);
    }
    drop(world);
    unsafe { callback(data) };
    let mut world = lock();
    record(&mut world, Operation::LaunchHost, stream as usize, code::OK)
}

/// The simulation's backend table.
pub(crate) fn api() -> Api {
    Api {
        init,
        last_driver_error,
        discover,
        context,
        context_free,
        stream,
        stream_sync,
        stream_free,
        import,
        import_free,
        import_grant,
        peer_access,
        copy_d2d,
        event,
        event_free,
        event_record,
        event_query,
        event_sync,
        launch_host,
    }
}

/// Read bytes from a simulated client allocation.
pub fn read_allocation(fd: &OwnedFd, offset: u64, length: usize) -> Vec<u8> {
    let file = unsafe { File::from_raw_fd(fd.as_raw_fd()) };
    let mut out = vec![0; length];
    file.read_exact_at(&mut out, offset).unwrap();
    std::mem::forget(file);
    out
}

/// Write bytes into a simulated client allocation, as a client would.
pub fn write_allocation(fd: &OwnedFd, offset: u64, bytes: &[u8]) {
    let file = unsafe { File::from_raw_fd(fd.as_raw_fd()) };
    file.write_all_at(bytes, offset).unwrap();
    std::mem::forget(file);
}
