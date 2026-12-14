//! Fake GPUs for tests. No CUDA, driver or hardware needed.
//!
//! The simulation implements the same small backend table as the native
//! CUDA backend. Client allocations are memfds, and copies run immediately
//! when queued, so tests can check the bytes without timing. One-shot faults
//! and a call trace keep failure paths testable.
//!
//! 1. Create a [`Simulation`] with [`SimDevice`]s and [`Simulation::enter`] it.
//! 2. [`crate::Gpu::load`] now uses it.
//! 3. Script one-shot failures with [`Simulation::fault`].
//! 4. Check live resources with [`Simulation::live`].

use crate::ffi::{self, Api, Out, RawDevice, code, flag};
use std::{
    cell::RefCell,
    collections::{BTreeMap, VecDeque},
    ffi::{c_int, c_void},
    fs::File,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::fs::{FileExt, MetadataExt},
    },
    sync::{Arc, Mutex, MutexGuard},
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
    CopyH2d,
    Event,
    EventFree,
    EventRecord,
    EventQuery,
    EventSync,
    LaunchHost,
    HostAlloc,
    HostFree,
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
    pub host: usize,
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
    context: usize,
    file: File,
    size: u64,
}

struct HostMemory {
    _bytes: Box<[u8]>,
}

#[derive(Default)]
struct World {
    devices: Vec<SimDevice>,
    next: usize,
    contexts: BTreeMap<usize, SimContext>,
    streams: BTreeMap<usize, SimStream>,
    imports: BTreeMap<usize, SimImport>,
    events: BTreeMap<usize, ()>,
    host: BTreeMap<usize, HostMemory>,
    allocations: BTreeMap<(u64, u64), i32>,
    faults: BTreeMap<Operation, VecDeque<c_int>>,
    trace: Vec<Event>,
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
            host: world.host.len(),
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
    // The caller keeps its descriptor; the simulated GPU gets its own.
    let duplicate = unsafe { libc::dup(fd) };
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
    let owner = world
        .allocations
        .get(&(metadata.dev(), metadata.ino()))
        .copied();
    if owner != Some(ordinal) {
        return record(&mut world, Operation::Import, 0, code::EDEVICE);
    }
    let handle = id(&mut world);
    world.imports.insert(
        handle,
        SimImport {
            context: context as usize,
            file,
            size,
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
    record(&mut world, Operation::ImportFree, handle, result)
}

unsafe extern "C" fn copy_h2d(
    stream: *mut c_void,
    destination: *mut c_void,
    offset: u64,
    source: *const c_void,
    length: u64,
) -> c_int {
    let mut world = lock();
    if let Some(code) = fault(&mut world, Operation::CopyH2d, destination as usize) {
        return code;
    }
    let Some(stream_context) = world
        .streams
        .get(&(stream as usize))
        .map(|stream| stream.context)
    else {
        return record(&mut world, Operation::CopyH2d, 0, code::EINVAL);
    };
    let valid_context = world
        .contexts
        .get(&stream_context)
        .is_some_and(|context| context.ordinal >= 0);
    if !valid_context {
        return record(&mut world, Operation::CopyH2d, 0, code::EDEVICE);
    }
    let Some(import) = world.imports.get_mut(&(destination as usize)) else {
        return record(&mut world, Operation::CopyH2d, 0, code::EINVAL);
    };
    if import.context != stream_context {
        return record(&mut world, Operation::CopyH2d, 0, code::EDEVICE);
    }
    if length == 0 || offset > import.size || length > import.size - offset {
        return record(&mut world, Operation::CopyH2d, 0, code::ERANGE);
    }
    let bytes = unsafe { std::slice::from_raw_parts(source.cast::<u8>(), length as usize) };
    let result = match import.file.write_all_at(bytes, offset) {
        Ok(()) => code::OK,
        Err(_) => code::EUNAVAILABLE,
    };
    record(&mut world, Operation::CopyH2d, destination as usize, result)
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
    let result = if world.events.contains_key(&handle) {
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
    drop(world);
    unsafe { callback(data) };
    let mut world = lock();
    record(&mut world, Operation::LaunchHost, stream as usize, code::OK)
}

unsafe extern "C" fn host_alloc(context: *mut c_void, size: u64, out: Out) -> c_int {
    let mut world = lock();
    if let Some(code) = fault(&mut world, Operation::HostAlloc, context as usize) {
        return code;
    }
    if !world.contexts.contains_key(&(context as usize)) || size == 0 {
        return record(&mut world, Operation::HostAlloc, 0, code::EINVAL);
    }
    let bytes = vec![0u8; size as usize].into_boxed_slice();
    let pointer = bytes.as_ptr() as usize;
    world.host.insert(pointer, HostMemory { _bytes: bytes });
    unsafe { *out = pointer as *mut c_void };
    record(&mut world, Operation::HostAlloc, pointer, code::OK)
}

unsafe extern "C" fn host_free(_context: *mut c_void, pointer: *mut c_void) -> c_int {
    let mut world = lock();
    if let Some(code) = fault(&mut world, Operation::HostFree, pointer as usize) {
        return code;
    }
    let result = if world.host.remove(&(pointer as usize)).is_some() {
        code::OK
    } else {
        code::EINVAL
    };
    record(&mut world, Operation::HostFree, pointer as usize, result)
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
        copy_h2d,
        event,
        event_free,
        event_record,
        event_query,
        event_sync,
        launch_host,
        host_alloc,
        host_free,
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
