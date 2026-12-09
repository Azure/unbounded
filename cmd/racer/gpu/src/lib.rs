//! CUDA support for the dataplane's GPU helper.
//!
//! This crate provides the small amount of CUDA the helper needs: discovery,
//! primary contexts, importing a client's exported allocation, streams,
//! fences and completion callbacks.
//!
//! The `native` backend calls the CUDA driver through [`cudarc`] with
//! `dynamic-loading`, so building needs no CUDA toolkit and a node without
//! `libcuda.so.1` gets [`Error::Unavailable`]. The `simulation` backend is an
//! in-process fake for tests. Handles are `Send` and `Sync` except [`Stream`],
//! which is only `Send`: one thread drives a stream at a time.
//!
//! A failed free or synchronize leaks the resource on purpose and counts it
//! in [`Gpu::leaked`].
//!
//! Hardware-free tests: `cargo test -p racer-gpu --features dst`.
//! Real GPU tests: `make racer-gpu-test`.

#[cfg(all(feature = "native", target_os = "linux"))]
mod native;

mod ffi;

#[cfg(any(test, feature = "dst"))]
pub mod simulation;

pub use ffi::flag;

use ffi::{Api, Out, RawDevice};
use std::{
    ffi::{c_int, c_void},
    ops::Range,
    os::fd::{AsRawFd, OwnedFd},
    ptr::NonNull,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

/// Result type for this crate.
pub type Result<T> = std::result::Result<T, Error>;

/// Errors from this crate.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// No backend, no driver, or the feature is not built in.
    Unavailable,

    /// Bad arguments or handle.
    InvalidRequest,

    /// An offset or length is outside a buffer or the request window.
    InvalidRange,

    /// The allocation is on another GPU.
    WrongDevice,

    /// A CUDA driver call failed with this status.
    Driver(i32),

    /// Host or device memory allocation failed.
    OutOfMemory,

    /// The resource is still in use.
    Busy,

    /// The call failed and a resource was leaked on purpose.
    Leaked,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Driver(code) => write!(f, "GPU driver call failed with status {code}"),
            other => write!(f, "{other:?}"),
        }
    }
}

impl std::error::Error for Error {}

/// A GPU's compute mode (`CUcomputemode`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ComputeMode {
    /// Several contexts may share the GPU.
    Default,

    /// No contexts allowed.
    Prohibited,

    /// One process at a time.
    ExclusiveProcess,

    /// Unknown, or the query failed.
    Other(i32),
}

impl ComputeMode {
    fn from_raw(value: i32) -> Self {
        match value {
            0 => Self::Default,
            2 => Self::Prohibited,
            3 => Self::ExclusiveProcess,
            other => Self::Other(other),
        }
    }
}

/// One GPU from discovery.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeviceInfo {
    /// CUDA device ordinal.
    pub ordinal: i32,

    /// GPU UUID.
    pub uuid: [u8; 16],

    /// Lowercase PCI address, for example `0000:3b:00.0`.
    pub pci_bus_id: String,

    /// NUMA node from sysfs, if known.
    pub numa_node: Option<u32>,

    /// Compute mode.
    pub compute_mode: ComputeMode,

    /// `flag::*` capability bits.
    pub flags: u32,

    /// Device memory in bytes.
    pub total_memory: u64,
}

impl DeviceInfo {
    /// Whether the dataplane can use this GPU: default compute mode and
    /// support for importing POSIX fd allocations.
    pub fn usable(&self) -> bool {
        self.compute_mode == ComputeMode::Default
            && self.flags & (flag::VMM | flag::POSIX_FD) == flag::VMM | flag::POSIX_FD
    }

    /// The UUID in `GPU-xxxxxxxx-xxxx-...` form, as `nvidia-smi` prints it.
    pub fn display_id(&self) -> String {
        display_id(&self.uuid)
    }

    fn from_raw(raw: &RawDevice) -> Self {
        let end = raw
            .pci_bus_id
            .iter()
            .position(|&byte| byte == 0)
            .unwrap_or(raw.pci_bus_id.len());
        Self {
            ordinal: raw.ordinal,
            uuid: raw.uuid,
            pci_bus_id: String::from_utf8_lossy(&raw.pci_bus_id[..end]).into_owned(),
            numa_node: u32::try_from(raw.numa_node).ok(),
            compute_mode: ComputeMode::from_raw(raw.compute_mode),
            flags: raw.flags,
            total_memory: raw.total_memory,
        }
    }
}

/// A GPU UUID in `GPU-xxxxxxxx-xxxx-...` form.
pub fn display_id(uuid: &[u8; 16]) -> String {
    let hex: String = uuid.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(
        "GPU-{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

/// A loaded backend. Cheap to clone.
#[derive(Clone)]
pub struct Gpu {
    shared: Arc<Shared>,

    #[cfg(any(test, feature = "dst"))]
    simulation: Option<simulation::Simulation>,
}

struct Shared {
    api: Api,
    leaks: AtomicU64,
}

impl Shared {
    fn check(&self, code: c_int) -> Result<()> {
        let driver = unsafe { (self.api.last_driver_error)() };
        ffi::check(code, driver)
    }

    fn leak(&self) {
        self.leaks.fetch_add(1, Ordering::Relaxed);
    }
}

/// Returned by [`Gpu::enter_thread`].
pub struct ThreadGuard {
    #[cfg(any(test, feature = "dst"))]
    _environment: Option<simulation::Environment>,
}

/// Call a backend function that writes a handle.
fn create(shared: &Shared, call: impl FnOnce(Out) -> c_int) -> Result<NonNull<c_void>> {
    let mut out = std::ptr::null_mut();
    shared.check(call(&mut out))?;
    NonNull::new(out).ok_or(Error::InvalidRequest)
}

impl Gpu {
    /// Load the backend and initialize CUDA. Inside a
    /// [`simulation::Simulation::enter`] scope this uses the simulation.
    pub fn load() -> Result<Self> {
        #[cfg(any(test, feature = "dst"))]
        let simulation = simulation::current();
        #[cfg(any(test, feature = "dst"))]
        let api = match simulation {
            Some(_) => simulation::api(),
            None => Api::load()?,
        };
        #[cfg(not(any(test, feature = "dst")))]
        let api = Api::load()?;
        let shared = Arc::new(Shared {
            api,
            leaks: AtomicU64::new(0),
        });
        shared.check(unsafe { (shared.api.init)() })?;
        Ok(Self {
            shared,
            #[cfg(any(test, feature = "dst"))]
            simulation,
        })
    }

    /// Every GPU, including ones that are not [`DeviceInfo::usable`].
    pub fn devices(&self) -> Result<Vec<DeviceInfo>> {
        let mut raw = vec![RawDevice::default(); 64];
        let count = unsafe { (self.shared.api.discover)(raw.as_mut_ptr(), raw.len() as u32) };
        self.shared.check(count.min(0))?;
        let count = usize::try_from(count).map_err(|_| Error::InvalidRequest)?;
        if count > raw.len() {
            return Err(Error::InvalidRequest);
        }
        Ok(raw[..count].iter().map(DeviceInfo::from_raw).collect())
    }

    /// The usable GPUs only.
    pub fn usable_devices(&self) -> Result<Vec<DeviceInfo>> {
        Ok(self
            .devices()?
            .into_iter()
            .filter(DeviceInfo::usable)
            .collect())
    }

    /// Retain a GPU's primary context.
    pub fn context(&self, ordinal: i32) -> Result<Context> {
        let raw = create(&self.shared, |out| unsafe {
            (self.shared.api.context)(ordinal, out)
        })?;
        Ok(Context(Arc::new(ContextInner {
            shared: self.shared.clone(),
            raw,
            ordinal,
        })))
    }

    /// Make this backend usable on the calling thread. Native CUDA calls bind
    /// their own context; the simulation is entered for the guard's lifetime.
    pub fn enter_thread(&self) -> ThreadGuard {
        ThreadGuard {
            #[cfg(any(test, feature = "dst"))]
            _environment: match (&self.simulation, simulation::current()) {
                (Some(simulation), None) => Some(simulation.enter()),
                _ => None,
            },
        }
    }

    /// Resources leaked on purpose since this backend was loaded.
    pub fn leaked(&self) -> u64 {
        self.shared.leaks.load(Ordering::Relaxed)
    }
}

/// A retained primary context. Clones share it.
#[derive(Clone)]
pub struct Context(Arc<ContextInner>);

struct ContextInner {
    shared: Arc<Shared>,
    raw: NonNull<c_void>,
    ordinal: i32,
}

impl Drop for ContextInner {
    fn drop(&mut self) {
        if unsafe { (self.shared.api.context_free)(self.raw.as_ptr()) } != 0 {
            self.shared.leak();
        }
    }
}

// The backend guards its own state; handles are owned by the context.
unsafe impl Send for ContextInner {}
unsafe impl Sync for ContextInner {}

impl Context {
    /// The CUDA device ordinal.
    pub fn ordinal(&self) -> i32 {
        self.0.ordinal
    }

    /// Leaks seen by this context's backend.
    pub fn leaked(&self) -> u64 {
        self.0.shared.leaks.load(Ordering::Relaxed)
    }

    /// A pool of reusable events for [`Stream::fence_in`].
    pub fn event_pool(&self, limit: usize) -> EventPool {
        EventPool(Arc::new(EventPoolInner {
            context: self.clone(),
            idle: Mutex::new(Vec::new()),
            limit,
            created: AtomicU64::new(0),
        }))
    }

    /// Create a non-blocking stream.
    pub fn stream(&self) -> Result<Stream> {
        let shared = &self.0.shared;
        let raw = create(shared, |out| unsafe {
            (shared.api.stream)(self.0.raw.as_ptr(), out)
        })?;
        Ok(Stream {
            context: self.clone(),
            raw,
        })
    }

    /// Import a client allocation and map all `allocation_size` bytes
    /// read-write. Writes are allowed only inside `window`. On success the
    /// driver takes ownership of `fd`; on failure the caller keeps it.
    pub fn import(
        &self,
        fd: OwnedFd,
        allocation_size: u64,
        window: Range<u64>,
    ) -> Result<ImportedAllocation> {
        if window.start >= window.end || window.end > allocation_size {
            return Err(Error::InvalidRange);
        }
        let shared = &self.0.shared;
        let raw = create(shared, |out| unsafe {
            (shared.api.import)(self.0.raw.as_ptr(), fd.as_raw_fd(), allocation_size, out)
        })?;
        Ok(ImportedAllocation(Arc::new(ImportInner {
            context: self.clone(),
            raw,
            size: allocation_size,
            window,
        })))
    }
}

/// A client allocation mapped into the dataplane's context.
pub struct ImportedAllocation(Arc<ImportInner>);

struct ImportInner {
    context: Context,
    raw: NonNull<c_void>,
    size: u64,
    window: Range<u64>,
}

impl Drop for ImportInner {
    fn drop(&mut self) {
        let shared = &self.context.0.shared;
        if unsafe { (shared.api.import_free)(self.raw.as_ptr()) } != 0 {
            shared.leak();
            std::mem::forget(self.context.clone());
        }
    }
}

unsafe impl Send for ImportInner {}
unsafe impl Sync for ImportInner {}

impl ImportedAllocation {
    /// Size of the imported allocation.
    pub fn size(&self) -> u64 {
        self.0.size
    }

    /// The writable window.
    pub fn window(&self) -> Range<u64> {
        self.0.window.clone()
    }

    /// The GPU it lives on.
    pub fn ordinal(&self) -> i32 {
        self.0.context.ordinal()
    }
}

/// CUDA events of one context kept for reuse by [`Stream::fence_in`].
#[derive(Clone)]
pub struct EventPool(Arc<EventPoolInner>);

struct EventPoolInner {
    context: Context,
    idle: Mutex<Vec<NonNull<c_void>>>,
    limit: usize,
    created: AtomicU64,
}

unsafe impl Send for EventPoolInner {}
unsafe impl Sync for EventPoolInner {}

impl EventPool {
    /// Idle events held now.
    pub fn idle(&self) -> usize {
        self.0
            .idle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    /// Events this pool has created so far.
    pub fn created(&self) -> u64 {
        self.0.created.load(Ordering::Relaxed)
    }

    /// The GPU the events belong to.
    pub fn ordinal(&self) -> i32 {
        self.0.context.ordinal()
    }

    fn take(&self) -> Result<NonNull<c_void>> {
        let idle = self
            .0
            .idle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pop();
        if let Some(raw) = idle {
            return Ok(raw);
        }
        let shared = &self.0.context.0.shared;
        let raw = create(shared, |out| unsafe {
            (shared.api.event)(self.0.context.0.raw.as_ptr(), out)
        })?;
        self.0.created.fetch_add(1, Ordering::Relaxed);
        Ok(raw)
    }

    fn give(&self, raw: NonNull<c_void>) {
        let mut idle = self
            .0
            .idle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if idle.len() < self.0.limit {
            idle.push(raw);
            return;
        }
        drop(idle);
        let shared = &self.0.context.0.shared;
        if unsafe { (shared.api.event_free)(raw.as_ptr()) } != 0 {
            shared.leak();
        }
    }
}

impl Drop for EventPoolInner {
    fn drop(&mut self) {
        let shared = &self.context.0.shared;
        let idle = std::mem::take(
            self.idle
                .get_mut()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
        for raw in idle {
            if unsafe { (shared.api.event_free)(raw.as_ptr()) } != 0 {
                shared.leak();
            }
        }
    }
}

/// A point in a stream's queued work.
pub struct Fence {
    context: Context,
    raw: NonNull<c_void>,
    pool: Option<EventPool>,
}

// SAFETY: a fence owns a backend event shared through a context.
unsafe impl Send for Fence {}
unsafe impl Sync for Fence {}

impl Fence {
    /// Whether the captured work has completed. Never blocks.
    pub fn poll(&self) -> Result<bool> {
        let shared = &self.context.0.shared;
        let code = unsafe { (shared.api.event_query)(self.raw.as_ptr()) };
        if code == ffi::code::EBUSY {
            return Ok(false);
        }
        shared.check(code)?;
        Ok(true)
    }

    /// Wait for the captured work.
    pub fn wait(&self) -> Result<()> {
        let shared = &self.context.0.shared;
        shared.check(unsafe { (shared.api.event_sync)(self.raw.as_ptr()) })
    }

    /// The GPU of the stream it marks.
    pub fn ordinal(&self) -> i32 {
        self.context.ordinal()
    }
}

impl Drop for Fence {
    fn drop(&mut self) {
        let shared = self.context.0.shared.clone();
        if let Some(pool) = self.pool.take() {
            if unsafe { (shared.api.event_sync)(self.raw.as_ptr()) } == 0 {
                pool.give(self.raw);
                return;
            }
            shared.leak();
            std::mem::forget(self.context.clone());
            return;
        }
        if unsafe { (shared.api.event_free)(self.raw.as_ptr()) } != 0 {
            shared.leak();
            std::mem::forget(self.context.clone());
        }
    }
}

/// A boxed [`Stream::on_complete`] callback.
type HostCallback = Box<dyn FnOnce() + Send + 'static>;

/// Run an [`Stream::on_complete`] callback exactly once. A panic is caught:
/// it must not unwind into CUDA.
///
/// # Safety
///
/// `data` must come from `Box::into_raw(Box::new(callback))` and must not be
/// used again.
unsafe extern "C" fn host_callback(data: *mut c_void) {
    if data.is_null() {
        return;
    }
    let callback = unsafe { Box::from_raw(data.cast::<HostCallback>()) };
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || (*callback)()));
}

/// A CUDA stream. Work is visible only after [`Stream::synchronize`].
///
/// A stream is `Send` but not `Sync`: one thread drives it at a time.
///
/// ```compile_fail
/// fn sync<T: Sync>() {}
/// sync::<racer_gpu::Stream>();
/// ```
///
/// ```
/// fn send<T: Send>() {}
/// send::<racer_gpu::Stream>();
/// ```
pub struct Stream {
    context: Context,
    raw: NonNull<c_void>,
}

// SAFETY: one thread drives a stream at a time.
unsafe impl Send for Stream {}

impl Stream {
    fn shared(&self) -> &Arc<Shared> {
        &self.context.0.shared
    }

    /// Mark everything queued so far.
    pub fn fence(&self) -> Result<Fence> {
        let shared = self.shared();
        let raw = create(shared, |out| unsafe {
            (shared.api.event)(self.context.0.raw.as_ptr(), out)
        })?;
        self.record(raw, None)
    }

    /// [`Stream::fence`] with an event from `pool`.
    pub fn fence_in(&self, pool: &EventPool) -> Result<Fence> {
        if !Arc::ptr_eq(&pool.0.context.0, &self.context.0) {
            return Err(Error::WrongDevice);
        }
        let raw = pool.take()?;
        self.record(raw, Some(pool.clone()))
    }

    fn record(&self, raw: NonNull<c_void>, pool: Option<EventPool>) -> Result<Fence> {
        let shared = self.shared();
        let code = unsafe { (shared.api.event_record)(raw.as_ptr(), self.raw.as_ptr()) };
        let fence = Fence {
            context: self.context.clone(),
            raw,
            pool,
        };
        shared.check(code)?;
        Ok(fence)
    }

    /// Run `callback` on a backend thread once all work queued so far
    /// completes. It must not call CUDA or anything in this crate.
    pub fn on_complete(&self, callback: Box<dyn FnOnce() + Send + 'static>) -> Result<()> {
        let shared = self.shared();
        let data = Box::into_raw(Box::new(callback)).cast::<c_void>();
        let code = unsafe { (shared.api.launch_host)(self.raw.as_ptr(), host_callback, data) };
        if code != 0 {
            // SAFETY: on error the backend never calls `host_callback`.
            drop(unsafe { Box::from_raw(data.cast::<HostCallback>()) });
        }
        shared.check(code)
    }

    /// The GPU this stream runs on.
    pub fn ordinal(&self) -> i32 {
        self.context.ordinal()
    }

    /// Wait for all queued work.
    pub fn synchronize(&self) -> Result<()> {
        self.shared()
            .check(unsafe { (self.shared().api.stream_sync)(self.raw.as_ptr()) })
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        let shared = self.context.0.shared.clone();
        if unsafe { (shared.api.stream_free)(self.raw.as_ptr()) } != 0 {
            shared.leak();
            std::mem::forget(self.context.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_ids_match_nvidia_smi() {
        assert_eq!(
            display_id(&[
                0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0, 1, 2, 3, 4, 5, 6, 7, 8
            ]),
            "GPU-12345678-9abc-def0-0102-030405060708"
        );
    }

    #[test]
    fn compute_modes_map_known_values() {
        assert_eq!(ComputeMode::from_raw(0), ComputeMode::Default);
        assert_eq!(ComputeMode::from_raw(2), ComputeMode::Prohibited);
        assert_eq!(ComputeMode::from_raw(3), ComputeMode::ExclusiveProcess);
        assert_eq!(ComputeMode::from_raw(-1), ComputeMode::Other(-1));
    }
}
