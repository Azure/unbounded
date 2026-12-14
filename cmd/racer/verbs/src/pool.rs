//! Registered page buffers and their ownership states.
//!
//! See `designs/racer-verbs.md`, "Page buffer pool". One registered region
//! per device is split into equal page buffers. Each buffer has exactly one
//! state at a time, kept in an atomic array so other threads can observe it.
//!
//! The type system enforces who may touch the memory:
//!
//! - [`RegisteredPage`] (`Owned`) gives `&[u8]`. It is the only way Rust
//!   code can see page memory, and it exists only while no memory window
//!   covers the buffer and no work request uses it.
//! - Every other state is held by the owner thread as a [`Buffer`] token,
//!   which has no slice or pointer API at all. The owner moves a token to
//!   `Owned` only after the fence (receive completion, then a signaled
//!   `LOCAL_INV` completion).
//!
//! Page buffers only receive. Writes read caller memory in place through the
//! device's implicit on-demand paging region, which every pool holds.
//!
//! The pool is one fixed registered region, sized at activation.
//!
//! Lifetime: [`RegisteredPage`] holds an `Arc<PoolShared>`. [`Pool`] owns the
//! region. When the pool is dropped while any page is still alive, or while
//! any buffer is `Leaked` or `Quarantined`, the region is leaked on purpose
//! (never deregistered) and the charge is quarantined, so the memory stays
//! valid and counted for as long as anything may use it.

use std::{
    cell::RefCell,
    rc::Rc,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU8, AtomicUsize, Ordering},
    },
    task::Waker,
};

use futures::task::AtomicWaker;

use crate::{Error, GuardOwner, Result, ffi::NativeRegion};

/// Ownership state of one page buffer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BufferState {
    /// On the free list. No CPU or NIC access.
    Free,

    /// Owner posted a `BIND_MW` over it.
    Binding,

    /// The window's rkey was sent in a `Grant`: the peer may write.
    Exposed,

    /// Owner posted a signaled `LOCAL_INV`: the peer may write until its CQE.
    Invalidating,

    /// Held by a [`RegisteredPage`]: CPU reads, no NIC access.
    Owned,

    /// Its link is breaking: the NIC may still write until the QP is gone.
    Quarantined,

    /// Destroy failed: never reused, counted forever.
    Leaked,
}

const STATES: [BufferState; 7] = [
    BufferState::Free,
    BufferState::Binding,
    BufferState::Exposed,
    BufferState::Invalidating,
    BufferState::Owned,
    BufferState::Quarantined,
    BufferState::Leaked,
];

impl BufferState {
    fn code(self) -> u8 {
        STATES.iter().position(|s| *s == self).unwrap() as u8
    }

    fn from_code(code: u8) -> Self {
        STATES[code as usize]
    }

    /// States the owner holds as a [`Buffer`] token.
    fn owner_held(self) -> bool {
        matches!(
            self,
            Self::Binding | Self::Exposed | Self::Invalidating | Self::Quarantined
        )
    }
}

/// Lock ignoring poison. Critical sections here never panic midway.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Buffer counts of a rail's host pool, shared by the owner, its clients,
/// and every received page. A snapshot may be stale by the time it is used.
#[derive(Debug, Default)]
pub(crate) struct Tally {
    /// Free buffers.
    free: AtomicUsize,

    /// Buffers in the pool.
    total: AtomicUsize,
}

impl Tally {
    /// Free and total buffers.
    pub(crate) fn free_and_total(&self) -> (usize, usize) {
        (
            self.free.load(Ordering::Relaxed),
            self.total.load(Ordering::Relaxed),
        )
    }
}

/// State shared by the owner and every received page of one pool.
pub(crate) struct PoolShared {
    /// Start of the registered memory. Valid while any `Arc` exists (see the
    /// module docs).
    base: *mut u8,

    buffer_len: usize,

    states: Box<[AtomicU8]>,

    free: Mutex<Vec<u32>>,

    /// The owner, woken when a buffer returns.
    owner: AtomicWaker,

    /// Counts of the rail's pool, kept with `free`.
    tally: Arc<Tally>,
}

// SAFETY: `base` is only dereferenced through `RegisteredPage`, which
// exclusively holds one buffer index in a state with no NIC access, and the
// memory outlives every `Arc<PoolShared>`.
unsafe impl Send for PoolShared {}
unsafe impl Sync for PoolShared {}

impl PoolShared {
    /// `count` free buffers of `buffer_len` at `base`, counted in `tally`.
    fn new(base: *mut u8, buffer_len: usize, count: usize, tally: Arc<Tally>) -> Self {
        tally.free.fetch_add(count, Ordering::Relaxed);
        tally.total.fetch_add(count, Ordering::Relaxed);
        Self {
            base,
            buffer_len,
            states: (0..count)
                .map(|_| AtomicU8::new(BufferState::Free.code()))
                .collect(),
            // Pop from the end, so reverse to hand out low indices first.
            free: Mutex::new((0..count as u32).rev().collect()),
            owner: AtomicWaker::new(),
            tally,
        }
    }

    /// Number of page buffers.
    pub(crate) fn count(&self) -> usize {
        self.states.len()
    }

    /// Current state of buffer `index`.
    pub(crate) fn state(&self, index: u32) -> BufferState {
        BufferState::from_code(self.states[index as usize].load(Ordering::Acquire))
    }

    /// Number of buffers in `state`.
    pub(crate) fn count_in(&self, state: BufferState) -> usize {
        (0..self.states.len() as u32)
            .filter(|&i| self.state(i) == state)
            .count()
    }

    fn set(&self, index: u32, state: BufferState) {
        self.states[index as usize].store(state.code(), Ordering::Release);
    }

    /// Take a free buffer and move it to `state`.
    fn pop(&self, state: BufferState) -> Option<u32> {
        let mut free = lock(&self.free);
        let index = free.pop()?;
        self.tally.free.fetch_sub(1, Ordering::Relaxed);
        drop(free);
        debug_assert_eq!(self.state(index), BufferState::Free);
        self.set(index, state);
        Some(index)
    }

    /// Return buffer `index` to the free list and wake the owner.
    fn push(&self, index: u32) {
        self.set(index, BufferState::Free);
        let mut free = lock(&self.free);
        free.push(index);
        self.tally.free.fetch_add(1, Ordering::Relaxed);
        drop(free);
        self.owner.wake();
    }

    /// Register the owner's waker for returned buffers.
    pub(crate) fn register_owner(&self, waker: &Waker) {
        self.owner.register(waker);
    }

    /// Pointer to buffer `index`.
    fn ptr(&self, index: u32) -> *mut u8 {
        // In bounds: index < count and the region holds count * buffer_len.
        unsafe { self.base.add(index as usize * self.buffer_len) }
    }
}

/// An owner-held page buffer in a state with possible NIC access.
///
/// No slice or pointer API: the owner can only post it, move it between
/// owner states, or turn it into a [`RegisteredPage`] after the fence.
#[must_use = "a dropped token loses track of a registered buffer"]
#[derive(Debug, Eq, PartialEq)]
pub(crate) struct Buffer {
    index: u32,
}

fn quiet(shared: &PoolShared) -> bool {
    (0..shared.count() as u32)
        .all(|i| matches!(shared.state(i), BufferState::Free | BufferState::Owned))
}

/// The owner's side of one device's fixed page pool. Not `Send`.
pub(crate) struct Pool {
    shared: Arc<PoolShared>,

    /// `None` only during drop.
    region: Option<Rc<NativeRegion>>,

    buffer_len: usize,

    /// The device's implicit on-demand paging region: the local key for
    /// every write source. `None` only during drop.
    implicit: Option<Rc<NativeRegion>>,

    quota: Arc<GuardOwner>,

    /// The owner's waker, registered for returned buffers.
    waker: RefCell<Option<Waker>>,
}

impl Pool {
    /// Split `region` into `region.length() / buffer_len` receive buffers and
    /// write from caller memory through `implicit` (from
    /// [`NativeRegion::implicit`]).
    ///
    /// `buffer_len` must be nonzero and at most `u32::MAX`, the region must
    /// hold at least one buffer, and `implicit` must be implicit.
    pub(crate) fn new(
        region: Rc<NativeRegion>,
        implicit: Rc<NativeRegion>,
        buffer_len: usize,
        quota: Arc<GuardOwner>,
    ) -> Result<Self> {
        if !implicit.is_implicit() || buffer_len == 0 || buffer_len > u32::MAX as usize {
            return Err(Error::InvalidConfiguration);
        }

        let count = region.length() / buffer_len;
        if count == 0 || count > u32::MAX as usize {
            return Err(Error::InvalidConfiguration);
        }
        let base = region.as_ptr();
        if base.is_null() {
            return Err(Error::Io);
        }

        let shared = Arc::new(PoolShared::new(
            base,
            buffer_len,
            count,
            Arc::new(Tally::default()),
        ));
        Ok(Self {
            shared,
            region: Some(region),
            buffer_len,
            implicit: Some(implicit),
            quota,
            waker: RefCell::new(None),
        })
    }

    /// Register the owner's waker for returned buffers.
    pub(crate) fn register_owner(&self, waker: &Waker) {
        self.shared.register_owner(waker);
        *self.waker.borrow_mut() = Some(waker.clone());
    }

    /// The registered region every buffer lives in.
    pub(crate) fn region_of(&self, _buffer: &Buffer) -> &Rc<NativeRegion> {
        self.region.as_ref().unwrap()
    }

    /// State shared with received pages.
    pub(crate) fn shared_arc(&self) -> Arc<PoolShared> {
        self.shared.clone()
    }

    /// State shared with received pages.
    #[cfg(test)]
    pub(crate) fn shared(&self) -> &Arc<PoolShared> {
        &self.shared
    }

    /// The registered region.
    #[cfg(test)]
    pub(crate) fn region(&self) -> &Rc<NativeRegion> {
        self.region.as_ref().unwrap()
    }

    /// Counts of the pool.
    pub(crate) fn tally(&self) -> &Arc<Tally> {
        &self.shared.tally
    }

    /// The implicit on-demand paging region that write sources go through.
    pub(crate) fn implicit(&self) -> &Rc<NativeRegion> {
        self.implicit.as_ref().unwrap()
    }

    /// Byte offset of `buffer` in its region.
    pub(crate) fn offset(&self, buffer: &Buffer) -> u64 {
        buffer.index as u64 * self.buffer_len as u64
    }

    /// Take a free host buffer straight into an owner `state`.
    pub(crate) fn take(&self, state: BufferState) -> Option<Buffer> {
        assert!(state.owner_held() && state != BufferState::Quarantined);
        self.shared.pop(state).map(|index| Buffer { index })
    }

    /// Move an owner-held buffer to another owner `state`.
    pub(crate) fn set(&self, buffer: &Buffer, state: BufferState) {
        assert!(state.owner_held());
        self.shared.set(buffer.index, state);
    }

    /// Fence done (or nothing was ever exposed): return to `Free`.
    pub(crate) fn release(&self, buffer: Buffer) {
        self.shared.push(buffer.index);
    }

    /// Fence done after a write: hand `len` bytes to the CPU as `Owned`.
    pub(crate) fn own(
        &self,
        buffer: Buffer,
        len: usize,
    ) -> std::result::Result<RegisteredPage, Buffer> {
        if len == 0 || len > self.buffer_len {
            return Err(buffer);
        }

        let shared = self.shared.clone();
        shared.set(buffer.index, BufferState::Owned);

        Ok(RegisteredPage {
            shared,
            index: buffer.index,
            len,
        })
    }

    /// Destroy failed: the buffer is never reused.
    pub(crate) fn leak(&self, buffer: Buffer) {
        self.shared.set(buffer.index, BufferState::Leaked);
    }

    /// True if the NIC can no longer touch any buffer: each one is free or
    /// held by a received page, which only the CPU reads.
    pub(crate) fn nic_quiet(&self) -> bool {
        quiet(&self.shared)
    }

    /// Received pages still alive outside the owner.
    pub(crate) fn outstanding(&self) -> usize {
        Arc::strong_count(&self.shared) - 1
    }

    /// True if dropping now would deregister the region: no buffer is
    /// outside `Free`.
    pub(crate) fn idle(&self) -> bool {
        self.outstanding() == 0 && self.shared.count_in(BufferState::Free) == self.shared.count()
    }
}

impl Drop for Pool {
    /// Deregister when idle. Otherwise leak the region and its charge: the
    /// NIC or a page may still use the memory.
    fn drop(&mut self) {
        if !self.idle() {
            self.quota.quarantine();
            std::mem::forget(self.quota.clone());
            std::mem::forget(self.implicit.take());
            std::mem::forget(self.region.take());
        }
    }
}

/// A received page: no window covers it and no work request uses it.
///
/// The only way to read received registered memory. `Send` and `Sync`.
/// Dropping it, on any thread, returns the buffer to the pool.
pub struct RegisteredPage {
    shared: Arc<PoolShared>,

    index: u32,

    len: usize,
}

impl RegisteredPage {
    /// The received bytes.
    pub fn bytes(&self) -> &[u8] {
        // SAFETY: state `Owned`: this value exclusively holds the buffer and
        // the NIC cannot write it; the memory outlives `shared`.
        unsafe { std::slice::from_raw_parts(self.shared.ptr(self.index), self.len) }
    }

    /// Number of received bytes.
    pub fn len(&self) -> usize {
        self.len
    }

    /// True if no bytes were received. Never true for a delivered page.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The free and total buffer counts of the rail this page came from, a
    /// snapshot that may be stale by the time it is used.
    pub fn pool_free(&self) -> (usize, usize) {
        self.shared.tally.free_and_total()
    }
}

impl std::fmt::Debug for RegisteredPage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RegisteredPage")
            .field("index", &self.index)
            .field("len", &self.len)
            .finish()
    }
}

impl Drop for RegisteredPage {
    fn drop(&mut self) {
        self.shared.push(self.index);
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::atomic::AtomicUsize,
        task::{Wake, Waker},
    };

    use super::*;
    use crate::{
        ffi::{Access, NativeDevice, lifetime_tests},
        simulation::{Device, Simulation},
    };

    const LEN: usize = 4096;

    fn device(sim: &Simulation) -> Rc<NativeDevice> {
        let node = sim
            .with_devices(vec![Device::new("sim0", [1; 16])])
            .unwrap();
        let _scope = node.enter();
        Rc::new(crate::ffi::discover().unwrap().remove(0))
    }

    /// A pool of `count` buffers plus its charge observer.
    fn pool(sim: &Simulation, count: usize) -> (Pool, lifetime_tests::QuotaObserver) {
        let device = device(sim);
        let (quota, observer) = lifetime_tests::quota();
        let region = NativeRegion::with_access(
            device.clone(),
            count * LEN + 100,
            Access::PAGES,
            quota.clone(),
        )
        .unwrap();
        let implicit = NativeRegion::implicit(device, quota.clone()).unwrap();
        (Pool::new(region, implicit, LEN, quota).unwrap(), observer)
    }

    struct Count(AtomicUsize);

    impl Wake for Count {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    /// Bad buffer lengths and regions too small for one buffer are refused.
    fn configuration_is_validated() {
        let sim = Simulation::new();
        let device = device(&sim);
        let (quota, _) = lifetime_tests::quota();
        let implicit = || NativeRegion::implicit(device.clone(), quota.clone()).unwrap();
        let small =
            NativeRegion::with_access(device.clone(), LEN - 1, Access::PAGES, quota.clone())
                .unwrap();
        assert_eq!(
            Pool::new(small, implicit(), LEN, quota.clone()).err(),
            Some(Error::InvalidConfiguration)
        );
        let region =
            NativeRegion::with_access(device.clone(), LEN, Access::PAGES, quota.clone()).unwrap();
        assert_eq!(
            Pool::new(region.clone(), implicit(), 0, quota.clone()).err(),
            Some(Error::InvalidConfiguration)
        );
        // Writes need the implicit region; an ordinary region is refused.
        let ordinary =
            NativeRegion::with_access(device.clone(), LEN, Access::PAGES, quota.clone()).unwrap();
        assert_eq!(
            Pool::new(region, ordinary, LEN, quota.clone()).err(),
            Some(Error::InvalidConfiguration)
        );
        drop(device);
        assert_eq!(sim.live_resources(), 0, "failed pools deregister");
    }

    #[test]
    /// The receive path: Free, Binding, Exposed, Invalidating, Owned, Free.
    fn receive_transitions_end_owned_then_free() {
        let sim = Simulation::new();
        let (pool, charge) = pool(&sim, 2);
        let shared = pool.shared().clone();
        assert_eq!(shared.count(), 2);
        assert_eq!(shared.buffer_len, LEN);
        assert_eq!(pool.region().length(), 2 * LEN + 100);
        let buffer = pool.take(BufferState::Binding).unwrap();
        assert_eq!(buffer.index, 0);
        assert_eq!(pool.offset(&buffer), 0);
        assert_eq!(shared.state(0), BufferState::Binding);
        pool.set(&buffer, BufferState::Exposed);
        assert_eq!(shared.state(0), BufferState::Exposed);
        pool.set(&buffer, BufferState::Invalidating);
        // Too long or empty: the token comes back untouched.
        let buffer = pool.own(buffer, LEN + 1).unwrap_err();
        let buffer = pool.own(buffer, 0).unwrap_err();
        assert_eq!(shared.state(0), BufferState::Invalidating);
        let page = pool.own(buffer, 10).unwrap();
        assert_eq!(shared.state(0), BufferState::Owned);
        assert_eq!(page.bytes(), [0; 10]);
        assert_eq!((page.len(), page.is_empty()), (10, false));
        assert_eq!(pool.outstanding(), 2, "the page and the test's clone");
        drop(page);
        assert_eq!(shared.state(0), BufferState::Free);
        assert!(
            !pool.idle(),
            "the test's shared clone counts as outstanding"
        );
        drop(shared);
        assert!(pool.idle());
        drop(pool);
        assert_eq!(charge.get(), 0);
        assert_eq!(sim.live_resources(), 0, "region and device are freed");
    }

    #[test]
    /// Exhaustion refuses; a page dropped on another thread wakes the owner
    /// and its buffer is reusable.
    fn exhaustion_and_cross_thread_return() {
        let sim = Simulation::new();
        let (pool, _charge) = pool(&sim, 1);
        let shared = pool.shared().clone();
        let owner = Arc::new(Count(AtomicUsize::new(0)));
        shared.register_owner(&Waker::from(owner.clone()));
        let buffer = pool.take(BufferState::Binding).unwrap();
        assert!(pool.take(BufferState::Binding).is_none());
        let page = pool.own(buffer, 3).unwrap();
        std::thread::spawn(move || {
            assert_eq!(page.bytes(), [0; 3]);
            drop(page);
        })
        .join()
        .unwrap();
        assert_eq!(owner.0.load(Ordering::SeqCst), 1);
        let buffer = pool.take(BufferState::Binding).unwrap();
        pool.release(buffer);
        drop(shared);
        assert!(pool.idle());
    }

    #[test]
    /// Dropping the pool while a page is alive leaks the region and charge,
    /// so the page stays readable and counted.
    fn region_outlives_pages() {
        let sim = Simulation::new();
        let (pool, charge) = pool(&sim, 1);
        let buffer = pool.take(BufferState::Binding).unwrap();
        let page = pool.own(buffer, 4).unwrap();
        let live = sim.live_resources();
        drop(pool);
        assert_eq!(page.bytes(), [0; 4]);
        drop(page);
        assert_eq!(charge.get(), 1, "leaked region keeps the guard");
        assert_eq!(sim.live_resources(), live, "the device and regions stay");
    }

    #[test]
    /// A leaked (or quarantined) buffer keeps the region and guard forever.
    fn leaked_buffer_keeps_guard() {
        for state in [BufferState::Leaked, BufferState::Quarantined] {
            let sim = Simulation::new();
            let (pool, charge) = pool(&sim, 2);
            let buffer = pool.take(BufferState::Exposed).unwrap();
            if state == BufferState::Leaked {
                pool.leak(buffer);
            } else {
                pool.set(&buffer, BufferState::Quarantined);
                // The token is dropped with the pool (owner shutdown).
                let _ = buffer;
            }
            assert_eq!(pool.shared().state(0), state);
            assert!(pool.outstanding() == 0 && !pool.idle());
            let live = sim.live_resources();
            drop(pool);
            assert_eq!(charge.get(), 1);
            assert_eq!(sim.live_resources(), live);
        }
    }
}
