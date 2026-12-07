//! Per-link (QP) owner state: tags, grants, and the fence.
//!
//! See `designs/racer-verbs.md`, "Links" and "Memory safety rules". A
//! [`Link`] is one RC QP used in both directions. It lives on the owner
//! thread and is driven by [`Link::poll`]. Any anomaly returns a [`Break`];
//! the owner then calls [`Link::destroy`] (QP to ERR and destroy) until it
//! succeeds, and only then are the link's buffers free again.
//!
//! Work request ids: bits 63..56 kind, 31..0 receive slot, send slot, or tag.
//!
//! The signed HTTP grant carries the destination rkey and address, so a
//! write posts as soon as the sender has the grant. There is no in-band
//! grant, release, or credit traffic; a grant is revoked at its deadline,
//! and a write that arrives after revocation breaks the link.

use std::{
    collections::{BTreeMap, VecDeque},
    rc::Rc,
    sync::{Arc, atomic::AtomicBool},
    time::{Duration, Instant},
};

use crate::{
    Endpoint, Error, GuardOwner, Result,
    channel::{Completer, Op, op},
    control::{CONTROL_LEN, ControlKind, ControlMessage},
    ffi::{
        Access, MemoryWindow, NativeDevice, NativeQueuePair, NativeRegion, WorkCompletion, opcode,
    },
    pool::{Buffer, BufferState, Pool, RegisteredPage},
};

/// A link not `Ready` this long after creation breaks.
pub const SETUP_TIMEOUT: Duration = Duration::from_secs(5);

/// After sending `Close`, break at the latest this long later.
pub(crate) const CLOSE_GRACE: Duration = Duration::from_secs(1);

const SEND_CTL: u8 = 1;
const RECV_CTL: u8 = 2;
const WRITE: u8 = 3;
const BIND: u8 = 4;
const INVALIDATE: u8 = 5;

/// Work request id for `kind` and `index`.
fn wr(kind: u8, index: u32) -> u64 {
    (u64::from(kind) << 56) | u64::from(index)
}

/// One QP incarnation. Never reused within a process.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, PartialOrd, Ord)]
pub struct Epoch(pub u64);

/// A grant the peer may write into.
#[derive(Debug)]
pub struct Granted {
    /// Per-link tag. The peer's write carries it as the immediate.
    pub tag: u32,

    /// Remote key the peer writes with.
    pub rkey: u32,

    /// Remote address the peer writes to.
    pub addr: u64,

    /// Resolves once the peer's write arrives, after the fence.
    pub arrival: Op<Arrival>,

    /// The request parked for a free grant slot or page buffer before this
    /// grant (see [`crate::Client::grant_parked`]).
    pub waited: bool,
}

/// How a grant ended.
#[derive(Debug)]
pub enum Arrival {
    /// Write with immediate observed and the window invalidated. Exclusive
    /// CPU access.
    Page(RegisteredPage),
}

/// Caller memory that a NIC may read in place for a [`Source`] write.
///
/// # Safety
///
/// While the value is only shared (accessed through `&`), every call to
/// [`bytes`](DirectBytes::bytes) must return the same initialized slice, the
/// same pointer and length, and those bytes must stay allocated and unchanged
/// until the value is dropped or mutably borrowed. The owner reads the slice
/// once when it accepts a write and lets the NIC read that address range
/// after the call returns, holding the `Arc` until the write completes or the
/// queue pair is destroyed.
///
/// Arbitrary [`AsRef`] types cannot be written directly, because nothing
/// stops a safe `AsRef` implementation from returning a different slice on
/// each call:
///
/// ```compile_fail
/// struct Shifting;
///
/// impl AsRef<[u8]> for Shifting {
///     fn as_ref(&self) -> &[u8] {
///         b"bytes"
///     }
/// }
///
/// let _ = rdma_verbs::Source::new(std::sync::Arc::new(Shifting));
/// ```
pub unsafe trait DirectBytes: Send + Sync + 'static {
    /// The bytes to write.
    fn bytes(&self) -> &[u8];
}

// SAFETY: a shared `Vec` cannot reallocate or change its contents.
unsafe impl DirectBytes for Vec<u8> {
    fn bytes(&self) -> &[u8] {
        self
    }
}

// SAFETY: a shared boxed slice cannot move or change its contents.
unsafe impl DirectBytes for Box<[u8]> {
    fn bytes(&self) -> &[u8] {
        self
    }
}

// SAFETY: a `'static` shared slice lives forever and never changes.
unsafe impl DirectBytes for &'static [u8] {
    fn bytes(&self) -> &[u8] {
        self
    }
}

/// Bytes to write into a peer's grant.
///
/// The NIC reads the caller's memory in place through the device's implicit
/// on-demand paging region. The owner holds the `Arc` until the write
/// completes or the QP is destroyed.
#[derive(Clone)]
pub struct Source(Arc<dyn DirectBytes>);

impl Source {
    /// Write `bytes` in place.
    pub fn new(bytes: Arc<dyn DirectBytes>) -> Self {
        Self(bytes)
    }

    /// Length in bytes.
    pub fn len(&self) -> usize {
        self.0.bytes().len()
    }

    /// True if empty. Empty sources cannot be written.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl std::fmt::Debug for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Source({})", self.len())
    }
}

/// Tags use the low 24 bits of the write's immediate.
pub(crate) const TAG_MASK: u32 = 0x00ff_ffff;

/// `(send_depth, recv_depth)` for `grants` grants per link.
pub(crate) fn depths(grants: u32) -> Option<(u32, u32)> {
    let recv = grants.checked_mul(2)?.checked_add(4)?;
    let send = recv.checked_add(grants.checked_mul(2)?.checked_add(4)?)?;

    (grants > 0).then_some((send, recv))
}

/// The largest grants per link whose QP and CQ fit `caps` in `mode`, or
/// `None` if not even one grant fits. Mirrors the sizing in
/// `NativeQueuePair::new_with_depth`: registration mode posts up to
/// `WRITE_WRS` send WRs per send, and the CQ holds every send and receive
/// WR. In window mode each grant binds its own memory window. A zero limit
/// means the device did not report it and leaves it unbounded.
pub(crate) fn max_grants(mode: crate::ffi::Mode, caps: &crate::ffi::Caps) -> Option<u32> {
    let limit = |v: u32| if v == 0 { u32::MAX } else { v };
    let per_send = match mode {
        crate::ffi::Mode::Window => 1,
        crate::ffi::Mode::Registration => crate::ffi::WRITE_WRS,
    };
    let fits = |g: u32| {
        depths(g).is_some_and(|(send, recv)| {
            send.checked_mul(per_send).is_some_and(|send_wrs| {
                send_wrs <= limit(caps.max_qp_wr)
                    && recv <= limit(caps.max_qp_wr)
                    && send_wrs
                        .checked_add(recv)
                        .is_some_and(|cq| cq <= limit(caps.max_cqe) && cq <= i32::MAX as u32)
            })
        }) && (mode != crate::ffi::Mode::Window || g <= limit(caps.max_mw))
    };
    if !fits(1) {
        return None;
    }
    // `fits` is monotonic: binary search the largest passing value.
    let (mut lo, mut hi) = (1u32, u32::MAX);
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if fits(mid) {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    Some(lo)
}

/// Who started the link.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Role {
    /// Ready once connected and its hello is queued.
    Initiator,

    /// Ready on its first receive completion.
    Responder,
}

/// Link lifecycle as seen by the owner.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Phase {
    /// QP created and receives posted, not connected.
    Created,

    /// Connected, waiting for the initiator's first message.
    Connecting,

    /// Data may flow.
    Ready,

    /// `Close` queued; break once sent or at `until`.
    Closing { until: Instant },
}

/// Why a link must be broken.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Break {
    /// Error completion or protocol violation.
    Error,

    /// The peer sent `Close`.
    PeerClosed,

    /// Our own `Close` finished (idle close or shutdown).
    Closed,

    /// Not ready within [`SETUP_TIMEOUT`].
    Timeout,
}

/// Fixed per-link parameters.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Limits {
    /// Max concurrent grants either side may hold against the other.
    pub(crate) grants: u32,

    /// Page buffer length; bounds grant and write lengths.
    pub(crate) buffer_len: u32,

    /// Ready with no traffic this long sends `Close`.
    pub(crate) idle: Duration,
}

enum GrantState {
    /// `BIND_MW` posted.
    Binding,

    /// The signed HTTP grant names the bound window: the peer may write.
    Exposed,

    /// Fenced `LOCAL_INV` queued or posted.
    Invalidating(Outcome),
}

enum Outcome {
    Written(u32),

    /// The grant deadline passed before the peer's write arrived.
    Revoked,

    /// Never exposed to the peer; the grant op fails with this.
    Canceled(Error),
}

/// A grant we issued (receiver side).
struct GrantEntry {
    length: u32,

    buffer: Option<Buffer>,

    window: usize,

    key: u32,

    state: GrantState,

    deadline: Instant,

    granted: Option<Completer<Granted>>,

    /// The request parked before this grant ([`Granted::waited`]).
    waited: bool,

    arrival: Option<Completer<Arrival>>,
}

/// Work waiting for send queue space or a control slot.
enum Outgoing {
    Hello,

    Close,

    Write {
        tag: u32,

        source: Payload,

        len: u32,

        rkey: u32,

        addr: u64,

        deadline: Instant,

        done: Completer<()>,
    },

    Bind(u32),

    Invalidate(u32),
}

impl Outgoing {
    fn control(&self) -> bool {
        matches!(self, Self::Hello | Self::Close)
    }
}

/// Caller memory a queued or posted write reads through the device's
/// implicit region. Held until the write completes or the QP is destroyed.
/// `addr` is the start of the slice captured when the write was accepted;
/// the posted length comes from the same slice.
struct Payload {
    bytes: Arc<dyn DirectBytes>,

    addr: u64,
}

/// Posted send-queue work.
enum InFlight {
    Control {
        slot: u32,

        done: Option<Completer<()>>,

        close: bool,
    },

    Write {
        source: Payload,

        done: Completer<()>,
    },

    Bind(u32),

    Invalidate(u32),
}

/// One RC QP and its owner-side state.
pub(crate) struct Link {
    // Declared first: dropped (stopped and freed) before the windows and
    // regions it may use.
    /// The only ledger of posted work: each send-queue request carries its
    /// [`InFlight`] record until it completes or the QP stops.
    qp: Rc<NativeQueuePair<InFlight>>,

    /// Memory windows by index. `None` slots are spare, listed in
    /// `spare_windows` for reuse.
    windows: Vec<Option<Rc<MemoryWindow>>>,

    spare_windows: Vec<usize>,

    /// The device, for memory windows.
    device: Rc<NativeDevice>,

    control: Rc<NativeRegion>,

    epoch: Epoch,

    role: Role,

    limits: Limits,

    phase: Phase,

    link_id: u64,

    send_depth: u32,

    recv_depth: u32,

    next_tag: u32,

    /// Free windows: one per grant, made with the link.
    free_windows: Vec<usize>,

    free_slots: Vec<u32>,

    grants: BTreeMap<u32, GrantEntry>,

    /// Grants we may hold: `min(local, peer)` once connected.
    grant_cap: u32,

    outbox: VecDeque<Outgoing>,

    /// Buffers held until the QP is destroyed.
    quarantine: Vec<Buffer>,

    /// Sources of failed posted writes, held until the QP is
    /// destroyed: the NIC may still read them.
    held: Vec<Arc<dyn DirectBytes>>,

    created: Instant,

    ready_since: Option<Instant>,

    last_used: Instant,

    close_sent: bool,

    /// The QP was ready (connected and, in registration mode, established
    /// by the connection manager) at some poll.
    established: bool,

    /// Ops were failed by `destroy`.
    failed: bool,

    /// The last poll read a full completion batch: more may wait in the CQ
    /// without raising a new channel event.
    more: bool,
}

impl Link {
    /// Post every control receive. On failure the QP exists, so the caller
    /// retires the link through its retried teardown path, never a drop.
    pub(crate) fn post_receives(&self) -> Result<()> {
        for slot in 0..self.recv_depth {
            self.qp.post_recv(
                wr(RECV_CTL, slot),
                &self.control,
                u64::from(slot) * CONTROL_LEN as u64,
                CONTROL_LEN as u32,
            )?;
        }
        Ok(())
    }

    /// Create the control region, windows, and QP. The link is
    /// [`Phase::Created`]; the caller must then [`Link::post_receives`].
    pub(crate) fn new(
        epoch: Epoch,
        role: Role,
        device: &Rc<NativeDevice>,
        quota: &Arc<GuardOwner>,
        limits: Limits,
        now: Instant,
        rng: &racer_io::Rng,
    ) -> Result<Self> {
        let (send_depth, recv_depth) = depths(limits.grants).ok_or(Error::InvalidConfiguration)?;
        let send_slots = recv_depth;
        // Allocate everything that can fail before the QP, so those failures
        // leave no QP to tear down.
        let control = NativeRegion::with_access(
            device.clone(),
            CONTROL_LEN * (recv_depth + send_slots) as usize,
            Access::CONTROL,
            quota.clone(),
        )?;
        let windows = (0..limits.grants)
            .map(|_| MemoryWindow::new(device))
            .collect::<Result<Vec<_>>>()?;
        let qp = NativeQueuePair::new_with_depth(
            device.clone(),
            quota.clone(),
            Arc::new(AtomicBool::new(false)),
            send_depth,
            recv_depth,
            rng,
        )?;

        Ok(Self {
            qp,
            free_windows: (0..windows.len()).rev().collect(),
            windows: windows.into_iter().map(Some).collect(),
            spare_windows: Vec::new(),
            device: device.clone(),
            control,
            epoch,
            role,
            limits,
            phase: Phase::Created,
            link_id: 0,
            send_depth,
            recv_depth,
            next_tag: 0,
            free_slots: (recv_depth..recv_depth + send_slots).rev().collect(),
            grants: BTreeMap::new(),
            grant_cap: limits.grants,
            outbox: VecDeque::new(),
            quarantine: Vec::new(),
            held: Vec::new(),
            created: now,
            ready_since: None,
            last_used: now,
            close_sent: false,
            established: false,
            more: false,
            failed: false,
        })
    }

    /// This QP's address for the peer.
    pub(crate) fn endpoint(&self) -> Endpoint {
        self.qp.endpoint
    }

    /// Our local grant limit, advertised to the peer.
    pub(crate) fn grant_limit(&self) -> u32 {
        self.limits.grants
    }

    pub(crate) fn epoch(&self) -> Epoch {
        self.epoch
    }

    pub(crate) fn role(&self) -> Role {
        self.role
    }

    pub(crate) fn phase(&self) -> Phase {
        self.phase
    }

    pub(crate) fn link_id(&self) -> u64 {
        self.link_id
    }

    /// When the link became `Ready`, if it did.
    pub(crate) fn ready_since(&self) -> Option<Instant> {
        self.ready_since
    }

    /// The first completion that broke the QP, if any.
    #[cfg(test)]
    pub(crate) fn failure(&self) -> Option<crate::ffi::Failure> {
        self.qp.failure()
    }

    /// Connect to the peer's QP. `peer_grants` is the peer's grant limit;
    /// we hold at most `min(local, peer_grants)` grants so the peer never
    /// sees more than it accepts. The initiator is `Ready` at once; the
    /// responder waits for its first receive.
    pub(crate) fn connect(
        &mut self,
        remote: Endpoint,
        peer_grants: u32,
        link_id: u64,
        now: Instant,
    ) -> Result<()> {
        if self.phase != Phase::Created || peer_grants == 0 {
            return Err(Error::InvalidRequest);
        }

        self.qp.connect(remote, self.role == Role::Initiator)?;
        self.grant_cap = self.limits.grants.min(peer_grants);
        self.link_id = link_id;

        match self.role {
            Role::Initiator => {
                self.outbox.push_back(Outgoing::Hello);
                self.ready(now);
            }
            Role::Responder => self.phase = Phase::Connecting,
        }

        Ok(())
    }

    fn ready(&mut self, now: Instant) {
        self.phase = Phase::Ready;
        self.ready_since = Some(now);
        self.last_used = now;
    }

    /// True while every grant slot of the link is held.
    pub(crate) fn grants_full(&self) -> bool {
        self.free_grant_slots() == 0
    }

    /// Grant slots of the link not held.
    pub(crate) fn free_grant_slots(&self) -> usize {
        (self.grant_cap as usize).saturating_sub(self.grants.len())
    }

    /// Bind a window over a free buffer. `done` gets the tag, remote key,
    /// address, and arrival op once the bind completes and the signed HTTP
    /// grant can name the window; `waited` is reported as
    /// [`Granted::waited`].
    ///
    /// When every grant slot ([`Self::grants_full`]) or every buffer of the
    /// pool is held, `done` comes back uncompleted, so the caller can fail
    /// it [`Error::Overloaded`] or park it until something frees.
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub(crate) fn grant(
        &mut self,
        pool: &Pool,
        length: u32,
        deadline: Instant,
        waited: bool,
        done: Completer<Granted>,
        now: Instant,
    ) -> Option<Completer<Granted>> {
        if self.phase != Phase::Ready {
            let _ = done.complete(Err(Error::Unavailable));
            return None;
        }

        if length == 0 || length > self.limits.buffer_len {
            let _ = done.complete(Err(Error::InvalidRange));
            return None;
        }

        if self.grants_full() {
            return Some(done);
        }

        let Some(buffer) = pool.take(BufferState::Binding) else {
            return Some(done);
        };

        let window = match self
            .free_windows
            .pop()
            .map_or_else(|| self.new_window(), Ok)
        {
            Ok(window) => window,
            Err(error) => {
                pool.release(buffer);
                let _ = done.complete(Err(error));
                return None;
            }
        };

        let tag = self.allocate_tag();
        self.last_used = now;
        self.grants.insert(
            tag,
            GrantEntry {
                length,
                buffer: Some(buffer),
                window,
                key: 0,
                state: GrantState::Binding,
                deadline,
                granted: Some(done),
                waited,
                arrival: None,
            },
        );
        self.outbox.push_back(Outgoing::Bind(tag));
        None
    }

    /// Make a window in a spare slot or a new one.
    fn new_window(&mut self) -> Result<usize> {
        let window = MemoryWindow::new(&self.device)?;
        Ok(match self.spare_windows.pop() {
            Some(index) => {
                self.windows[index] = Some(window);
                index
            }
            None => {
                self.windows.push(Some(window));
                self.windows.len() - 1
            }
        })
    }

    /// Return `window` to the free list.
    fn free_window(&mut self, window: usize) {
        self.free_windows.push(window);
    }

    /// Next nonzero tag not in use. Tags stay below 2^24: the adapter's
    /// registration mode carries a chunk count in the immediate's top byte.
    fn allocate_tag(&mut self) -> u32 {
        loop {
            self.next_tag = self.next_tag.wrapping_add(1) & TAG_MASK;

            if self.next_tag != 0 && !self.grants.contains_key(&self.next_tag) {
                return self.next_tag;
            }
        }
    }

    /// Write `source` into the peer's grant `tag` at `addr`/`rkey`.
    /// `done` resolves on the send completion.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn write(
        &mut self,
        tag: u32,
        rkey: u32,
        addr: u64,
        remote_len: u32,
        source: Source,
        deadline: Instant,
        done: Completer<()>,
        now: Instant,
    ) {
        if self.phase != Phase::Ready {
            let _ = done.complete(Err(Error::Unavailable));
            return;
        }

        if source.is_empty() || source.len() > self.limits.buffer_len as usize {
            let _ = done.complete(Err(Error::InvalidRange));
            return;
        }

        // Capture the caller's slice once: the NIC reads exactly this range,
        // so the length and the address must come from the same borrow.
        let slice = source.0.bytes();
        let (len, source_addr) = (slice.len(), slice.as_ptr() as u64);
        if len > remote_len as usize {
            let _ = done.complete(Err(Error::InvalidRange));
            return;
        }

        self.last_used = now;
        self.outbox.push_back(Outgoing::Write {
            tag,
            source: Payload {
                bytes: source.0,
                addr: source_addr,
            },
            len: len as u32,
            rkey,
            addr,
            deadline,
            done,
        });
    }

    /// Queue `Close` and break once it is sent or after `grace`.
    pub(crate) fn close(&mut self, now: Instant, grace: Duration) {
        if self.phase == Phase::Ready {
            self.outbox.push_back(Outgoing::Close);
            self.phase = Phase::Closing { until: now + grace };
        }
    }

    /// Whether the last poll left completions to reap at once: a full batch
    /// or synthetic completions, which raise no event.
    pub(crate) fn busy(&self) -> bool {
        self.more || self.qp.has_synthetic()
    }

    /// When this link next needs a poll without a wake source: `Some(t)`
    /// with `t` in the past means at once. Completions, connection manager
    /// events, commands, and returned buffers wake the owner on their own;
    /// this covers timers and work that raises no event.
    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        if self.busy() {
            return Some(self.created);
        }
        let mut next: Option<Instant> = None;
        let mut at = |t: Instant| next = Some(next.map_or(t, |n| n.min(t)));
        if matches!(self.phase, Phase::Created | Phase::Connecting) || !self.established {
            at(self.created + SETUP_TIMEOUT);
        }
        for grant in self.grants.values() {
            match grant.state {
                GrantState::Binding | GrantState::Exposed => at(grant.deadline),
                GrantState::Invalidating(_) => {}
            }
        }
        for outgoing in &self.outbox {
            if let Outgoing::Write { deadline, .. } = outgoing {
                at(*deadline);
            }
        }
        match self.phase {
            Phase::Ready => at(self.last_used + self.limits.idle),
            Phase::Closing { until } => at(until),
            Phase::Created | Phase::Connecting => {}
        }
        next
    }

    /// Reap completions, run timers, and post queued work.
    pub(crate) fn poll(&mut self, pool: &Pool, now: Instant) -> std::result::Result<(), Break> {
        self.established |= self.qp.ready();

        if (matches!(self.phase, Phase::Created | Phase::Connecting) || !self.established)
            && now >= self.created + SETUP_TIMEOUT
        {
            return Err(Break::Timeout);
        }

        let mut completions = Vec::new();

        let progressed = if self.phase == Phase::Created {
            Ok(0)
        } else {
            self.qp
                .progress_with(|c, record| completions.push((c, record)))
        };
        self.more = progressed
            .as_ref()
            .is_ok_and(|&n| n >= crate::ffi::POLL_BATCH);

        // Completions before a failed one are still valid. A `Close` among
        // them means the peer closed first; anything else is an error.
        for (completion, record) in completions {
            match self.complete(pool, completion, record, now) {
                Ok(()) => {}
                Err(Break::PeerClosed) => return Err(Break::PeerClosed),
                Err(error) if progressed.is_ok() => return Err(error),
                Err(_) => return Err(Break::Error),
            }
        }

        progressed.map_err(|_| Break::Error)?;

        self.expire(pool, now)?;

        if self.phase == Phase::Ready && now >= self.last_used + self.limits.idle {
            self.close(now, CLOSE_GRACE);
        }

        self.flush(pool)?;

        if let Phase::Closing { until } = self.phase
            && (self.close_sent || now >= until)
        {
            return Err(Break::Closed);
        }

        Ok(())
    }

    /// Handle one successful completion.
    fn complete(
        &mut self,
        pool: &Pool,
        c: WorkCompletion,
        record: Option<InFlight>,
        now: Instant,
    ) -> std::result::Result<(), Break> {
        if (c.id >> 56) as u8 == RECV_CTL {
            return self.received(pool, c.id as u32, c, now);
        }

        let inflight = record.ok_or(Break::Error)?;

        match inflight {
            InFlight::Control { slot, done, close } => {
                self.free_slots.push(slot);
                self.close_sent |= close;

                if let Some(done) = done {
                    let _ = done.complete(Ok(()));
                }
            }
            InFlight::Write { source: _, done } => {
                // Completed: the NIC no longer reads the source.
                let _ = done.complete(Ok(()));
            }
            InFlight::Bind(tag) => {
                let entry = self.grants.get_mut(&tag).ok_or(Break::Error)?;
                let abandoned = entry.granted.as_ref().is_none_or(Completer::is_abandoned);

                if abandoned || now >= entry.deadline {
                    let error = if abandoned {
                        Error::Canceled
                    } else {
                        Error::DeadlineExceeded
                    };
                    entry.state = GrantState::Invalidating(Outcome::Canceled(error));
                    self.outbox.push_back(Outgoing::Invalidate(tag));
                } else {
                    // The signed HTTP grant names the window. It is exposed as
                    // soon as the bind completes; the peer's write may arrive
                    // any time after the grant reaches it.
                    let buffer = entry.buffer.as_ref().ok_or(Break::Error)?;
                    let addr = pool.region_of(buffer).address() + pool.offset(buffer);
                    entry.state = GrantState::Exposed;
                    pool.set(buffer, BufferState::Exposed);
                    let (arrival, completer) = op();
                    entry.arrival = Some(completer);
                    if let Some(granted) = entry.granted.take() {
                        let _ = granted.complete(Ok(Granted {
                            tag,
                            rkey: entry.key,
                            addr,
                            arrival,
                            waited: entry.waited,
                        }));
                    }
                }
            }
            InFlight::Invalidate(tag) => {
                let mut entry = self.grants.remove(&tag).ok_or(Break::Error)?;
                let buffer = entry.buffer.take().ok_or(Break::Error)?;
                self.free_window(entry.window);
                let GrantState::Invalidating(outcome) = entry.state else {
                    return Err(Break::Error);
                };

                match outcome {
                    Outcome::Written(len) => {
                        let page = pool.own(buffer, len as usize).map(Arrival::Page).map_err(
                            |buffer| {
                                self.quarantine.push(buffer);
                                Break::Error
                            },
                        )?;

                        if let Some(arrival) = entry.arrival.take() {
                            // A dropped op hands the page back; dropping it frees the buffer.
                            let _ = arrival.complete(Ok(page));
                        }
                    }
                    Outcome::Revoked => {
                        pool.release(buffer);

                        if let Some(arrival) = entry.arrival.take() {
                            let _ = arrival.complete(Err(Error::DeadlineExceeded));
                        }
                    }
                    Outcome::Canceled(error) => {
                        pool.release(buffer);

                        if let Some(granted) = entry.granted.take() {
                            let _ = granted.complete(Err(error));
                        }
                    }
                }
            }
        }

        Ok(())
    }

    /// Handle a receive completion in control slot `slot`.
    fn received(
        &mut self,
        pool: &Pool,
        slot: u32,
        c: WorkCompletion,
        now: Instant,
    ) -> std::result::Result<(), Break> {
        if slot >= self.recv_depth || c.id != wr(RECV_CTL, slot) {
            return Err(Break::Error);
        }

        if self.phase == Phase::Connecting {
            self.ready(now);
        }

        let control = match c.opcode {
            opcode::RECV => {
                let len = (c.byte_len as usize).min(CONTROL_LEN);
                let mut bytes = [0u8; CONTROL_LEN];
                // SAFETY: the receive completed, so the NIC is done with this
                // slot until it is reposted below.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        self.control.as_ptr().add(slot as usize * CONTROL_LEN),
                        bytes.as_mut_ptr(),
                        len,
                    );
                }

                let bytes = if c.byte_len as usize == len {
                    &bytes[..len]
                } else {
                    // Longer than a slot cannot happen; reject it as a bad length.
                    &[][..]
                };

                let message =
                    ControlMessage::decode(bytes, self.link_id).map_err(|_| Break::Error)?;
                if message.kind == ControlKind::Close {
                    return Err(Break::PeerClosed);
                }
                Some(message.kind)
            }
            opcode::RECV_RDMA_WITH_IMM => None,
            _ => return Err(Break::Error),
        };

        self.qp
            .post_recv(
                c.id,
                &self.control,
                u64::from(slot) * CONTROL_LEN as u64,
                CONTROL_LEN as u32,
            )
            .map_err(|_| Break::Error)?;

        if control == Some(ControlKind::Hello) {
            return Ok(());
        }

        let tag = c.imm.ok_or(Break::Error)?;
        let entry = self.grants.get_mut(&tag).ok_or(Break::Error)?;

        if !matches!(entry.state, GrantState::Exposed)
            || c.byte_len == 0
            || c.byte_len > entry.length
        {
            return Err(Break::Error);
        }

        entry.state = GrantState::Invalidating(Outcome::Written(c.byte_len));
        pool.set(
            entry.buffer.as_ref().ok_or(Break::Error)?,
            BufferState::Invalidating,
        );
        self.outbox.push_back(Outgoing::Invalidate(tag));
        self.last_used = now;
        Ok(())
    }

    /// Revoke grants whose deadline passed and fail writes that never posted.
    fn expire(&mut self, pool: &Pool, now: Instant) -> std::result::Result<(), Break> {
        let mut revoked = Vec::new();

        for (&tag, entry) in &mut self.grants {
            if now < entry.deadline {
                continue;
            }

            match entry.state {
                // Revoke the window. A write that still arrives with the
                // revoked key is a remote access error and breaks the link.
                GrantState::Exposed => {
                    entry.state = GrantState::Invalidating(Outcome::Revoked);
                    if let Some(buffer) = &entry.buffer {
                        pool.set(buffer, BufferState::Invalidating);
                    }
                    revoked.push(tag);
                }
                // The bind completion checks the deadline.
                GrantState::Binding | GrantState::Invalidating(_) => {}
            }
        }

        for tag in revoked {
            self.outbox.push_back(Outgoing::Invalidate(tag));
        }

        let mut kept = VecDeque::with_capacity(self.outbox.len());

        for outgoing in self.outbox.drain(..) {
            match outgoing {
                Outgoing::Write { deadline, done, .. } if now >= deadline => {
                    // Never posted: the grant is unused at the receiver until
                    // its own deadline revokes it.
                    let _ = done.complete(Err(Error::DeadlineExceeded));
                }
                other => kept.push_back(other),
            }
        }

        self.outbox = kept;
        Ok(())
    }

    /// Post queued work that has send queue space and a control slot.
    fn flush(&mut self, pool: &Pool) -> std::result::Result<(), Break> {
        let mut i = 0;

        // A registration-mode QP connects asynchronously: nothing posts
        // until the connection manager established it.
        while i < self.outbox.len() && self.qp.ready() && self.qp.sends() < self.send_depth {
            let item = &self.outbox[i];
            if item.control() && self.free_slots.is_empty() {
                i += 1;
                continue;
            }

            let item = self.outbox.remove(i).unwrap();
            self.post(pool, item).map_err(|_| Break::Error)?;
        }

        Ok(())
    }

    /// Post one item. Callers checked send queue space and slots.
    fn post(&mut self, pool: &Pool, item: Outgoing) -> Result<()> {
        match item {
            Outgoing::Bind(tag) => {
                let entry = self.grants.get_mut(&tag).ok_or(Error::Io)?;
                let buffer = entry.buffer.as_ref().ok_or(Error::Io)?;
                let key = self.qp.bind_window(
                    wr(BIND, tag),
                    self.windows[entry.window].as_ref().ok_or(Error::Io)?,
                    pool.region_of(buffer),
                    pool.offset(buffer),
                    entry.length,
                    u64::from(self.limits.buffer_len),
                )?;
                entry.key = key;
                self.track(wr(BIND, tag), InFlight::Bind(tag));
            }
            Outgoing::Invalidate(tag) => {
                let entry = self.grants.get(&tag).ok_or(Error::Io)?;
                self.qp.invalidate_window(
                    wr(INVALIDATE, tag),
                    self.windows[entry.window].as_ref().ok_or(Error::Io)?,
                    entry.key,
                )?;
                self.track(wr(INVALIDATE, tag), InFlight::Invalidate(tag));
            }
            Outgoing::Write {
                tag,
                source,
                len,
                rkey,
                addr,
                done,
                ..
            } => {
                // The implicit region's offset is the virtual address.
                let posted = self.qp.write_imm(
                    wr(WRITE, tag),
                    pool.implicit(),
                    source.addr,
                    len,
                    addr,
                    rkey,
                    tag,
                );

                if let Err(error) = posted {
                    // Nothing reached the NIC: dropping the source is safe.
                    let _ = done.complete(Err(error));
                    return Err(error);
                }

                self.track(wr(WRITE, tag), InFlight::Write { source, done });
            }
            Outgoing::Hello => self.send_control(ControlKind::Hello, None, false)?,
            Outgoing::Close => self.send_control(ControlKind::Close, None, true)?,
        }

        Ok(())
    }

    /// Send a control message.
    fn send_control(
        &mut self,
        kind: ControlKind,
        done: Option<Completer<()>>,
        close: bool,
    ) -> Result<()> {
        let message = ControlMessage {
            link_id: self.link_id,
            kind,
        };
        self.send_raw(message, done, close)
    }

    fn send_raw(
        &mut self,
        message: ControlMessage,
        done: Option<Completer<()>>,
        close: bool,
    ) -> Result<()> {
        let slot = self.free_slots.pop().ok_or(Error::Overloaded)?;
        let offset = slot as usize * CONTROL_LEN;
        let bytes = message.encode();
        // SAFETY: a free send slot has no posted work request.
        unsafe {
            std::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                self.control.as_ptr().add(offset),
                CONTROL_LEN,
            );
        }

        if let Err(error) = self.qp.send(
            wr(SEND_CTL, slot),
            &self.control,
            offset as u64,
            CONTROL_LEN as u32,
        ) {
            self.free_slots.push(slot);
            if let Some(done) = done {
                let _ = done.complete(Err(error));
            }
            return Err(error);
        }

        self.track(wr(SEND_CTL, slot), InFlight::Control { slot, done, close });
        Ok(())
    }

    /// Attach `inflight` to the posted request `id` in the QP's ledger.
    fn track(&mut self, id: u64, inflight: InFlight) {
        self.qp.attach(id, inflight);
    }

    /// Fail every op with [`Error::Unavailable`], move every buffer to
    /// `Quarantined`, and destroy the QP. Returns `true` once the QP is
    /// destroyed and the buffers are `Free`; otherwise call again later.
    pub(crate) fn destroy(&mut self, pool: &Pool) -> bool {
        if !self.failed {
            self.failed = true;
            self.fail_all(pool);
        }

        if self.qp.stop().is_err() {
            return false;
        }

        for buffer in self.quarantine.drain(..) {
            pool.release(buffer);
        }

        self.held.clear();
        true
    }

    /// True while the QP's teardown runs on a reaper thread: the owner is
    /// woken when it finishes, so [`Self::destroy`] need not be retried soon.
    pub(crate) fn reaping(&self) -> bool {
        self.qp.reaping()
    }

    /// Owner shutdown after a failed destroy: the buffers are never reused.
    pub(crate) fn leak(&mut self, pool: &Pool) {
        if !self.failed {
            self.failed = true;
            self.fail_all(pool);
        }

        for buffer in self.quarantine.drain(..) {
            pool.leak(buffer);
        }

        // The NIC may still read these: never free them.
        std::mem::forget(std::mem::take(&mut self.held));
    }

    fn fail_all(&mut self, pool: &Pool) {
        let mut quarantine = Vec::new();

        for (_, mut entry) in std::mem::take(&mut self.grants) {
            if let Some(buffer) = entry.buffer.take() {
                quarantine.push(buffer);
            }

            if let Some(granted) = entry.granted.take() {
                let _ = granted.complete(Err(Error::Unavailable));
            }

            if let Some(arrival) = entry.arrival.take() {
                let _ = arrival.complete(Err(Error::Unavailable));
            }
        }

        for outgoing in self.outbox.drain(..) {
            match outgoing {
                Outgoing::Write { done, .. } => {
                    // Not posted: no NIC access, so the source drops now.
                    let _ = done.complete(Err(Error::Unavailable));
                }
                Outgoing::Hello | Outgoing::Close | Outgoing::Bind(_) | Outgoing::Invalidate(_) => {
                }
            }
        }

        for inflight in self.qp.take_records() {
            match inflight {
                InFlight::Write { source, done } => {
                    self.held.push(source.bytes);
                    let _ = done.complete(Err(Error::Unavailable));
                }
                InFlight::Control {
                    done: Some(done), ..
                } => {
                    let _ = done.complete(Err(Error::Unavailable));
                }
                _ => {}
            }
        }

        for buffer in &quarantine {
            pool.set(buffer, BufferState::Quarantined);
        }

        self.quarantine.extend(quarantine);
    }
}

#[cfg(test)]
mod tests;
