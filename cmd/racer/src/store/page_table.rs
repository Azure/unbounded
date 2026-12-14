//! The worker's page table: one index of stored pages, version and
//! freshness metadata, in-flight publications, per-cache bytes, and the
//! segment clock that evicts whole segments.
//!
//! Pages are interned once (`PageId -> PageSlot`) and caches once
//! (`CacheId -> CacheIdx`). Each stored slot keeps only its page key ID; the
//! immutable version descriptor lives once per version in a refcounted table
//! instead of being copied into every page.
mod intern;
mod slots;

use crate::error::Error;
use crate::error::Result;
use crate::model::CurrentVersion;
use crate::model::ExpiresAt;
use crate::model::ObjectId;
use crate::model::ObjectMetadata;
use crate::model::ObjectVersion;
use crate::model::PageId;
use crate::model::VersionMetadata;
use crate::model::WorkerId;
use crate::retention::Retention;
use crate::runtime::FixedHash;
use indexmap::IndexMap;
use indexmap::IndexSet;
use page_alloc::SegmentId;
use page_alloc::Segments;
use racer_wire::control::CacheId;
use racer_wire::control::KeyId;
use racer_wire::control::PrefillId;
use std::cell::Cell;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::SystemTime;

pub use slots::RecordLocation;

/// Whole Unix milliseconds, truncated, as the wire freshness domain requires.
fn unix_millis(now: SystemTime) -> Result<u128> {
    Ok(now
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| Error::Internal)?
        .as_millis())
}

/// Deadline implied by an observation time and the published TTL.
fn observation_deadline(observed_at: ExpiresAt, ttl: std::time::Duration) -> Option<ExpiresAt> {
    let observed = observed_at.to_unix_millis().ok()?;
    let ttl = u64::try_from(ttl.as_millis()).ok()?;
    let deadline = observed.checked_add(ttl)?;
    if deadline > crate::model::MAX_WIRE_INTEGER {
        return None;
    }
    ExpiresAt::from_unix_millis(deadline).ok()
}

/// One storage shard. The catalog budget is independent of retained page entries;
/// evicting a catalog item cannot remove a page's attached immutable descriptor.
pub struct PageTable {
    worker: WorkerId,

    metadata_capacity: usize,

    page_capacity: Cell<usize>,

    state: RefCell<State>,

    availability: Rc<crate::control::Availability>,

    reserved: Cell<usize>,

    /// Worker retention policy; startup wiring replaces it once.
    retention: RefCell<Rc<Retention>>,

    /// Segments backing the page table, bound when the segment clock starts.
    segments: RefCell<Option<Rc<Segments>>>,

    /// Free segment reserve maintained by the segment clock.
    free_reserve: Cell<usize>,

    /// Bumped on every mutable borrow of `state` through [`Self::state_mut`];
    /// see [`Self::generation`].
    generation: Cell<u64>,

    /// Keyring generation and age cursor of the unavailable-key sweep.
    key_sweep: Cell<(Option<u64>, Option<u64>)>,

    /// Worker time for freshness and retention scoring.
    clock: racer_io::Clock,
}
use crate::retention::Payload;
use intern::CacheTable;
use intern::KeyedState;
use intern::SlotInterner;
use slots::AgeCursor;
use slots::EntryView;
use slots::PageSlot;
use slots::SlotTicket;
use slots::Slots;
use slots::Writing;

/// Default page capacity before startup configuration.
const DEFAULT_PAGE_CAPACITY: usize = 65536;

/// Interned page slots for `capacity` pages.
fn page_slots(capacity: usize) -> Result<u32> {
    u32::try_from(capacity)
        .ok()
        .filter(|slots| *slots < u32::MAX)
        .ok_or(Error::InvalidConfiguration)
}

/// Interning hashes with a keyed SipHash seeded from the worker's random
/// source ([`PageTable::seed_page_hash`]): deterministic under simulation,
/// unpredictable in production.
type Interner = SlotInterner<PageId, KeyedState>;

/// Independent publish-order walks; see [`State::walk`].
#[derive(Clone, Copy, Debug)]
enum Walk {
    /// Unavailable-key sweep.
    KeySweep,
    /// Ownership refresh of resident pages.
    Ownership,
    /// Checkpoint traversal.
    Checkpoint,
    /// Startup-only rebuilds and whole-table scans.
    Rebuild,
}
impl Walk {
    fn cursor(self) -> AgeCursor {
        AgeCursor(match self {
            Self::KeySweep => 0,
            Self::Ownership => 1,
            Self::Checkpoint => 2,
            Self::Rebuild => 3,
        })
    }
}

/// A stored page borrowed from the table.
#[derive(Clone)]
struct PageView<'a> {
    page: &'a PageId,
    page_size: racer_wire::object::PageSize,
    location: RecordLocation,
    metadata: &'a VersionMetadata,
    key_id: KeyId,
}
impl PageView<'_> {
    /// Clone the stored entry without its page identity.
    fn into_entry(self) -> IndexedPage {
        IndexedPage {
            page_size: self.page_size,
            location: self.location,
            metadata: self.metadata.clone(),
            key_id: self.key_id,
        }
    }

    fn into_owned(self) -> (PageId, IndexedPage) {
        (self.page.clone(), self.into_entry())
    }
}

/// Slot arena, page and cache interning, and the per-slot key IDs and
/// payload charges. Created at first use and replaced by a resize.
struct Arena {
    disk: Slots,
    slots: Interner,
    caches: CacheTable<CacheId>,
    keys: Vec<KeyId>,
    /// Indexed payload charge of each stored page, released when the
    /// page leaves the table.
    charges: Vec<Option<Payload>>,
}
impl Arena {
    fn new(slots: u32, hash_key: KeyedState) -> Result<Self> {
        Ok(Self {
            disk: Slots::new(slots, slots as usize, 0).map_err(Error::from)?,
            slots: Interner::with_hasher(slots, hash_key),
            caches: CacheTable::default(),
            keys: vec![KeyId([0; 16]); slots as usize],
            charges: (0..slots).map(|_| None).collect(),
        })
    }
}

/// Page and catalog state of one worker.
struct State {
    /// Created at first use; see [`Arena`].
    arena: Option<Arena>,
    /// Bumped whenever the arena is replaced, so a reservation made in an
    /// earlier arena is recognized and dropped.
    epoch: u64,
    /// Interned page capacity.
    slot_count: u32,
    /// Stored pages (in-flight reservations excluded).
    stored: usize,
    /// Page size of every stored record. Fixed by the first stored page
    /// while the table is empty; a record cut at another size is refused.
    page_size: racer_wire::object::PageSize,
    /// Descriptor of each version with stored pages, and their count.
    versions: IndexMap<ObjectVersion, (VersionMetadata, usize), FixedHash>,
    /// Interning hash key.
    hash_key: KeyedState,

    metadata: IndexMap<ObjectVersion, VersionMetadata, FixedHash>,

    order: VecDeque<ObjectVersion>,

    current: IndexMap<ObjectId, CurrentVersion, FixedHash>,

    /// Reference-counted `CachePrefill` pins keeping pages in pinned segments.
    pins: PrefillPins,
}

const PIN_CAPACITY_PERCENT: usize = 50;

#[derive(Clone, Debug)]
struct PagePin {
    holders: usize,
    unstored: bool,
}

#[derive(Default)]
struct PrefillPins {
    by_prefill: IndexMap<PrefillId, IndexSet<PageId, FixedHash>, FixedHash>,
    by_page: IndexMap<PageId, PagePin, FixedHash>,
    unstored_pages: usize,
}

impl PrefillPins {
    fn contains(&self, page: &PageId) -> bool {
        self.by_page.contains_key(page)
    }

    fn has_holder(&self, prefill: &PrefillId, page: &PageId) -> bool {
        self.by_prefill
            .get(prefill)
            .is_some_and(|pages| pages.contains(page))
    }

    fn attach(&mut self, prefill: &PrefillId, page: &PageId, already_stored_pinned: bool) -> bool {
        let added = self
            .by_prefill
            .entry(prefill.clone())
            .or_default()
            .insert(page.clone());
        match self.by_page.get_mut(page) {
            Some(pin) => {
                if added {
                    pin.holders += 1;
                }
                if already_stored_pinned && pin.unstored {
                    pin.unstored = false;
                    self.unstored_pages -= 1;
                }
            }
            None => {
                debug_assert!(added);
                let unstored = !already_stored_pinned;
                if unstored {
                    self.unstored_pages += 1;
                }
                self.by_page.insert(
                    page.clone(),
                    PagePin {
                        holders: 1,
                        unstored,
                    },
                );
            }
        }
        added
    }

    fn mark_stored(&mut self, page: &PageId) {
        if let Some(pin) = self.by_page.get_mut(page)
            && pin.unstored
        {
            pin.unstored = false;
            self.unstored_pages -= 1;
        }
    }

    fn detach_holder(&mut self, prefill: &PrefillId, page: &PageId) -> bool {
        let removed = if let Some(pages) = self.by_prefill.get_mut(prefill) {
            let was_present = pages.shift_remove(page);
            if pages.is_empty() {
                self.by_prefill.shift_remove(prefill);
            }
            was_present
        } else {
            false
        };
        if !removed {
            return false;
        }
        if let Some(pin) = self.by_page.get_mut(page) {
            pin.holders -= 1;
            if pin.holders == 0 {
                if pin.unstored {
                    self.unstored_pages -= 1;
                }
                self.by_page.shift_remove(page);
                return true;
            }
        }
        false
    }

    fn remove_prefill(&mut self, prefill: &PrefillId) -> Vec<PageId> {
        let Some(pages) = self.by_prefill.shift_remove(prefill) else {
            return Vec::new();
        };
        let mut unpinned = Vec::new();
        for page in pages {
            if let Some(pin) = self.by_page.get_mut(&page) {
                pin.holders -= 1;
                if pin.holders == 0 {
                    if pin.unstored {
                        self.unstored_pages -= 1;
                    }
                    self.by_page.shift_remove(&page);
                    unpinned.push(page);
                }
            }
        }
        unpinned
    }

    fn purge_page(&mut self, page: &PageId) {
        let Some(pin) = self.by_page.shift_remove(page) else {
            return;
        };
        if pin.unstored {
            self.unstored_pages -= 1;
        }
        self.by_prefill.retain(|_, pages| {
            pages.shift_remove(page);
            !pages.is_empty()
        });
    }
}

/// Outcome of reserving a `CachePrefill` pin for one page.
pub enum PinReservation {
    /// Page is already stored in a pinned segment and now holds `prefill`.
    Resident,
    /// Page must be persisted via `StoreWriter::persist_pinned` and committed.
    Guard(PinGuard),
}

/// RAII reservation of a `CachePrefill` pin while its record is persisted.
pub struct PinGuard {
    index: Rc<PageTable>,
    prefill: PrefillId,
    page: PageId,
    added_holder: bool,
    committed: bool,
}

impl PinGuard {
    pub fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for PinGuard {
    fn drop(&mut self) {
        if self.committed || !self.added_holder {
            return;
        }
        let mut state = self.index.state_mut();
        if state.is_stored_pinned(&self.page) {
            return;
        }
        state.pins.detach_holder(&self.prefill, &self.page);
    }
}

/// A reserved publication of one page in the arena of `epoch`: the slot
/// reservation, then the appended record while its write is in flight.
struct Reservation {
    epoch: u64,
    slot: PageSlot,
    stage: Stage,
}
enum Stage {
    Reserved(SlotTicket),
    Writing(Writing),
    /// Only while [`State::append`] moves the ticket.
    Taken,
}
impl Reservation {
    fn location(&self) -> Option<RecordLocation> {
        match &self.stage {
            Stage::Writing(writing) => Some(writing.location()),
            Stage::Reserved(_) | Stage::Taken => None,
        }
    }
}

/// Capacity ownership acquired before a disk SQE. [`Self::append`] then
/// reserves the page's index slot and its record, whose write in flight keeps
/// the segment from eviction. Drop, including cancellation of the persisting
/// future, releases all of it.
pub struct PageTicket {
    index: Rc<PageTable>,
    counted: bool,
    reservation: Option<Reservation>,
}
impl Drop for PageTicket {
    fn drop(&mut self) {
        if std::mem::take(&mut self.counted) {
            self.index.reserved.set(self.index.reserved.get() - 1);
        }
        if let Some(reservation) = self.reservation.take() {
            self.index.state_mut().release(reservation);
        }
    }
}
impl PageTicket {
    /// Reserve `page`'s index slot and append `length` bytes for it. Keep the
    /// lease until the write completes. On error the ticket is unchanged and
    /// may be retried. `Overloaded` while another write of `page` is in flight.
    pub fn append(
        &mut self,
        page: &PageId,
        segments: &Segments,
        length: usize,
    ) -> Result<(page_alloc::SegmentLease, RecordLocation)> {
        let mut state = self.index.state_mut();
        if self.reservation.is_none() {
            self.reservation = Some(state.reserve(page)?);
        }
        state.append(
            page,
            self.reservation.as_mut().expect("reserved page"),
            segments,
            length,
        )
    }

    /// Publish the completed write at the location [`Self::append`] returned.
    pub fn publish(mut self, page: PageId, entry: IndexedPage) -> Result<()> {
        if std::mem::take(&mut self.counted) {
            self.index.reserved.set(self.index.reserved.get() - 1);
        }
        let Some(reservation) = self.reservation.take() else {
            return Err(Error::InvalidConfiguration);
        };
        let index = self.index.clone();
        drop(self);
        index.publish_with(page, entry, Some(reservation))
    }
}
#[derive(Clone, Debug)]
pub struct IndexedPage {
    pub location: RecordLocation,
    /// Page size the stored record was cut at.
    pub page_size: racer_wire::object::PageSize,
    pub metadata: VersionMetadata,
    pub key_id: KeyId,
}
#[derive(Clone)]
pub struct IndexSnapshot {
    /// Every entry owns its descriptor: no cross-shard catalog reference can dangle.
    pub entries: Vec<(PageId, IndexedPage)>,
    /// Bounded standalone descriptors, including HEAD-only and zero-length objects,
    /// on their page-zero owner. Current-version freshness is never recovered.
    pub metadata: Vec<VersionMetadata>,
}
impl IndexSnapshot {
    /// Structural checkpoint validation, in addition to checksum, ownership,
    /// capacity, geometry, and generation checks performed during recovery.
    pub fn validate_metadata(&self) -> Result<()> {
        let mut lengths: IndexMap<&ObjectVersion, &VersionMetadata, FixedHash> =
            IndexMap::default();
        for metadata in self
            .metadata
            .iter()
            .chain(self.entries.iter().map(|(_, entry)| &entry.metadata))
        {
            if let Some(old) = lengths.get(&metadata.version)
                && !old.compatible(metadata)
            {
                return Err(Error::CorruptRecord);
            }
            lengths.insert(&metadata.version, metadata);
        }
        for (page, entry) in &self.entries {
            entry.metadata.page_length_in(page, entry.page_size)?;
        }
        Ok(())
    }
}
impl PageTable {
    pub fn new(
        worker: WorkerId,
        metadata_capacity: usize,
        availability: Rc<crate::control::Availability>,
        clock: racer_io::Clock,
    ) -> Self {
        Self {
            clock: clock.clone(),
            worker,
            metadata_capacity,
            page_capacity: Cell::new(DEFAULT_PAGE_CAPACITY),
            state: RefCell::new(State::new(
                page_slots(DEFAULT_PAGE_CAPACITY).expect("default page slots"),
            )),
            availability,
            reserved: Cell::new(0),
            retention: RefCell::new(Rc::new(
                Retention::new(256 * 1024, clock.clone()).expect("valid bounded retention"),
            )),
            segments: RefCell::new(None),
            free_reserve: Cell::new(1),
            generation: Cell::new(0),
            key_sweep: Cell::default(),
        }
    }
    /// Mutable page state. Every caller counts as a mutation of checkpoint
    /// content, so a periodic checkpoint cannot skip a changed index.
    fn state_mut(&self) -> std::cell::RefMut<'_, State> {
        self.generation.set(self.generation.get().wrapping_add(1));
        self.state.borrow_mut()
    }

    /// Mutable page state for updates that never change checkpoint content:
    /// walk cursors and retention heat. Checkpoints record neither.
    fn state_cursor(&self) -> std::cell::RefMut<'_, State> {
        self.state.borrow_mut()
    }

    /// Mutation generation: changes whenever page or metadata state may have
    /// changed. Equal values mean an unchanged checkpoint image.
    pub fn generation(&self) -> u64 {
        self.generation.get()
    }

    /// Bind the segments used for capacity accounting.
    pub(super) fn bind_segments(&self, segments: Rc<Segments>, free_reserve: usize) {
        self.free_reserve.set(free_reserve.max(1));
        *self.segments.borrow_mut() = Some(segments);
    }

    /// Whether `page` currently has at least one `CachePrefill` pin (stored or in-flight).
    pub fn is_pinned(&self, page: &PageId) -> bool {
        self.state.borrow().pins.contains(page)
    }

    /// Whether `page` is readable and durably stored in a pinned segment.
    pub fn has_pinned_resident(&self, page: &PageId) -> Result<bool> {
        let state = self.state.borrow();
        let Some((_, slot, _)) = state.slot(page) else {
            return Ok(false);
        };
        let arena = state.arena.as_ref().expect("slot implies arena");
        if !self
            .availability
            .page(&page.version.object.cache, arena.keys[slot.0 as usize])
        {
            return Ok(false);
        }
        Ok(arena.disk.is_pinned(slot))
    }

    /// Whether `page` is durably stored in a pinned segment AND holds `prefill`.
    pub fn has_prefill_resident(&self, prefill: &PrefillId, page: &PageId) -> Result<bool> {
        if !self.state.borrow().pins.has_holder(prefill, page) {
            return Ok(false);
        }
        self.has_pinned_resident(page)
    }

    /// Reserve or attach a `CachePrefill` pin for `page` whose slab record is `record_bytes`.
    pub fn reserve_pin(
        self: &Rc<Self>,
        prefill: &PrefillId,
        page: &PageId,
        record_bytes: usize,
    ) -> Result<PinReservation> {
        if !self.available(&page.version.object.cache) {
            return Err(Error::Unavailable);
        }
        if self.has_pinned_resident(page)? {
            let mut state = self.state_mut();
            if state.is_stored_pinned(page) {
                state.pins.attach(prefill, page, true);
                return Ok(PinReservation::Resident);
            }
        }
        let mut state = self.state_mut();
        if !state.pins.contains(page) {
            let max_pages = self.page_capacity.get() * PIN_CAPACITY_PERCENT / 100;
            if max_pages == 0 || state.pins.by_page.len() + 1 > max_pages {
                return Err(Error::InsufficientPinCapacity);
            }
            if let Some(segments) = self.segments.borrow().as_ref() {
                let total = segments.count();
                let max_segments = (total * PIN_CAPACITY_PERCENT / 100)
                    .min(total.saturating_sub(self.free_reserve.get().max(1)));
                if max_segments == 0 {
                    return Err(Error::InsufficientPinCapacity);
                }
                let record_upper = (record_bytes.max(1) as u64).min(segments.segment_bytes());
                let per_segment = (segments.segment_bytes() / record_upper).max(1) as usize;
                let open_slots = (segments.pinned_open_remaining() / record_upper) as usize;
                let unstored = state.pins.unstored_pages + 1;
                let overflow = unstored.saturating_sub(open_slots);
                let extra_segments = overflow.div_ceil(per_segment);
                if state.pinned_segments() + extra_segments > max_segments {
                    return Err(Error::InsufficientPinCapacity);
                }
            }
        }
        let added_holder = state.pins.attach(prefill, page, false);
        Ok(PinReservation::Guard(PinGuard {
            index: self.clone(),
            prefill: prefill.clone(),
            page: page.clone(),
            added_holder,
            committed: false,
        }))
    }

    /// Release one `CachePrefill`'s pins on this worker.
    pub fn release_prefill(&self, prefill: &PrefillId) {
        self.state_mut().release_prefill(prefill);
    }

    /// Release pins of any `PrefillId` not present in `active`.
    pub fn retain_prefills<S: std::hash::BuildHasher>(
        &self,
        active: &std::collections::HashSet<PrefillId, S>,
    ) {
        let stale: Vec<PrefillId> = self
            .state
            .borrow()
            .pins
            .by_prefill
            .keys()
            .filter(|id| !active.contains(*id))
            .cloned()
            .collect();
        if stale.is_empty() {
            return;
        }
        let mut state = self.state_mut();
        for id in &stale {
            state.release_prefill(id);
        }
    }

    /// Release pins of any page for which `keep` returns `false` (for example,
    /// when pool scale-out moved the page's primary owner to another node).
    pub fn retain_owned_pins(&self, mut keep: impl FnMut(&PageId) -> bool) {
        let stale: Vec<PageId> = self
            .state
            .borrow()
            .pins
            .by_page
            .keys()
            .filter(|page| !keep(page))
            .cloned()
            .collect();
        if stale.is_empty() {
            return;
        }
        let mut state = self.state_mut();
        for page in &stale {
            state.pins.purge_page(page);
            if let Some(arena) = state.arena.as_mut()
                && let Some(slot) = arena.slots.get(page)
                && arena.disk.get(slot).is_some()
            {
                let _ = arena.disk.set_pinned(slot, false);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn pinned_segments(&self) -> usize {
        self.state.borrow().pinned_segments()
    }

    /// Worker time for this index's freshness and expiry decisions.
    pub fn clock(&self) -> &racer_io::Clock {
        &self.clock
    }
    fn available(&self, cache: &racer_wire::control::CacheId) -> bool {
        self.availability.metadata(cache)
    }
    pub fn worker(&self) -> WorkerId {
        self.worker
    }
    pub fn metadata_capacity(&self) -> usize {
        self.metadata_capacity
    }
    /// This worker's payload capacity for fair shares: the tighter of index
    /// entries times a full page and slab segments times segment bytes. Either
    /// one bounds how much payload the worker can keep resident. Segment space
    /// is ignored until segments are bound.
    pub fn disk_capacity(&self) -> u64 {
        let size = self.state.borrow().page_size.get();
        let pages = (self.page_capacity.get() as u64).saturating_mul(size);
        self.segments.borrow().as_ref().map_or(pages, |segments| {
            pages.min((segments.count() as u64).saturating_mul(segments.segment_bytes()))
        })
    }
    /// Startup only: key page interning from the worker's random source,
    /// so production hashing is unpredictable and simulation replays.
    pub fn seed_page_hash(&self, rng: &racer_io::Rng) -> Result<()> {
        let mut key = [0; 16];
        rng.fill(&mut key).map_err(|_| Error::Unavailable)?;
        self.state_mut().set_hash_key(KeyedState::from_bytes(key))
    }
    pub fn page_capacity(&self) -> usize {
        self.page_capacity.get()
    }
    pub fn set_page_capacity(&self, capacity: usize) -> Result<()> {
        let state = self.state.borrow();
        let used = state.len() + self.reserved.get();
        drop(state);
        if capacity == 0 || capacity < used {
            return Err(Error::InvalidConfiguration);
        }
        self.state_mut().resize(page_slots(capacity)?)?;
        self.page_capacity.set(capacity);
        Ok(())
    }
    pub fn lookup(&self, page: &PageId) -> Result<Option<IndexedPage>> {
        Ok(self
            .state
            .borrow()
            .get(page)
            .filter(|e| self.availability.page(&page.version.object.cache, e.key_id))
            .map(PageView::into_entry))
    }
    /// Allocation-free capacity preflight, not a slot reservation. Replacements
    /// remain admissible at capacity; new pages require an existing free slot.
    pub fn preflight_capacity(&self, page: &PageId) -> Result<()> {
        let state = self.state.borrow();
        if state.contains_key(page) || state.len() + self.reserved.get() < self.page_capacity.get()
        {
            Ok(())
        } else {
            Err(Error::Overloaded)
        }
    }
    pub fn retention(&self) -> Rc<Retention> {
        self.retention.borrow().clone()
    }
    pub fn set_retention(&self, retention: Rc<Retention>) {
        // Startup wiring only: replacing a live policy would invalidate read-side
        // clones and strand the payload charges of stored pages.
        assert!(
            self.state.borrow().len() == 0,
            "install retention before publishing pages"
        );
        *self.retention.borrow_mut() = retention;
    }
    /// Record a disk read of `page`, raising its segment's retention heat.
    pub fn touch(&self, page: &PageId) {
        // Heat only steers retention scoring; checkpoints never record it.
        self.state_cursor().touch(page);
    }
    /// Reserve one potential new mapping for `page`. A full index returns
    /// `Overloaded`; the caller frees entries with
    /// [`SegmentClock::reclaim_entries`], which evicts whole segments by score,
    /// so over-share caches lose space first. Replacement writes also reserve:
    /// concurrent invalidation may remove the old mapping while the SQE is in
    /// flight.
    pub(super) fn reserve_page_for(self: &Rc<Self>, _page: &PageId) -> Result<PageTicket> {
        let state = self.state.borrow();
        if state.len() + self.reserved.get() >= self.page_capacity.get() {
            return Err(Error::Overloaded);
        }
        drop(state);
        self.reserved.set(self.reserved.get() + 1);
        Ok(PageTicket {
            index: self.clone(),
            counted: true,
            reservation: None,
        })
    }
    /// Atomically publish a completed record with its immutable descriptor. Reject
    /// conflicting lengths for one version; never update current-version freshness.
    pub fn publish(&self, page: PageId, entry: IndexedPage) -> Result<()> {
        self.publish_with(page, entry, None)
    }
    /// [`Self::publish`] of a reserved write, or of a validated location
    /// when `reservation` is `None`. A reservation is always consumed.
    fn publish_with(
        &self,
        page: PageId,
        entry: IndexedPage,
        mut reservation: Option<Reservation>,
    ) -> Result<()> {
        let result = self.try_publish(page, entry, &mut reservation);
        if let Some(reservation) = reservation {
            self.state_mut().release(reservation);
        }
        result
    }
    fn try_publish(
        &self,
        page: PageId,
        entry: IndexedPage,
        reservation: &mut Option<Reservation>,
    ) -> Result<()> {
        if !self
            .availability
            .page(&page.version.object.cache, entry.key_id)
        {
            return Ok(());
        }
        Self::validate_descriptor(&entry.metadata)?;
        let payload_bytes = u64::from(entry.metadata.page_length_in(&page, entry.page_size)?);
        let mut state = self.state_mut();
        Self::check_length(&state, &entry.metadata)?;
        if !state.contains_key(&page)
            && state.len() + self.reserved.get() >= self.page_capacity.get()
        {
            return Err(Error::Overloaded);
        }
        let payload = self.retention().payload(payload_bytes, true);
        let inserted = match reservation.take() {
            Some(reservation) => state.publish(reservation, &page, entry),
            None => state.insert(page.clone(), entry).map(|()| true),
        };
        if inserted != Ok(true) {
            return inserted.map(drop);
        }
        state.charge(&page, payload);
        Ok(())
    }
    /// Look in both the standalone catalog and retained page entries for this exact
    /// version. This operation does not consult TTL or substitute another ETag.
    pub fn version(&self, version: &ObjectVersion) -> Result<Option<VersionMetadata>> {
        if !self.available(&version.object.cache) {
            return Ok(None);
        }
        let s = self.state.borrow();
        let descriptor = s
            .metadata
            .get(version)
            .or_else(|| s.version(version))
            .cloned();
        Ok(descriptor)
    }
    /// Page-zero owner only. Supports metadata-only objects without a dirty page,
    /// slab allocation, encryption record, or ciphertext reservation.
    pub fn publish_version(&self, metadata: VersionMetadata) -> Result<()> {
        if !self.available(&metadata.version.object.cache) {
            return Ok(());
        }
        Self::validate_descriptor(&metadata)?;
        let mut s = self.state_mut();
        Self::check_length(&s, &metadata)?;
        if self.metadata_capacity == 0 {
            return Err(Error::Overloaded);
        }
        if !s.metadata.contains_key(&metadata.version) {
            while s.metadata.len() >= self.metadata_capacity {
                Self::evict_one(&mut s);
            }
            s.order.push_back(metadata.version.clone());
        }
        s.metadata.insert(metadata.version.clone(), metadata);
        Ok(())
    }
    /// Latest freshness a fresh observation may claim right now. `None` means
    /// the origin is immutable, or the cache has no published origin and a
    /// self-deployed origin process defines freshness instead. Truncating `now`
    /// and adding the TTL matches the Azure origin because TTLs are whole
    /// milliseconds.
    fn metadata_bound(
        &self,
        cache: &racer_wire::control::CacheId,
        now: SystemTime,
    ) -> Result<Option<ExpiresAt>> {
        let Some(policy) = self
            .availability
            .metadata_policy(cache)
            .filter(|p| !p.immutable)
        else {
            return Ok(None);
        };
        let now = unix_millis(now)?;
        let bound = now
            .checked_add(policy.ttl.as_millis())
            .filter(|millis| *millis <= u128::from(crate::model::MAX_WIRE_INTEGER))
            .ok_or(Error::Internal)?;
        ExpiresAt::from_unix_millis(bound as u64)
            .map(Some)
            .map_err(|_| Error::Internal)
    }
    pub fn current(&self, object: &ObjectId) -> Result<Option<CurrentVersion>> {
        if !self.available(&object.cache) {
            return Ok(None);
        }
        let now = self.clock.wall_now();
        let policy = self
            .availability
            .metadata_policy(&object.cache)
            .filter(|policy| !policy.immutable);
        Ok(self
            .state
            .borrow()
            .current
            .get(object)
            .filter(|v| now < v.expires_at.as_system_time())
            .filter(|v| {
                let Some(policy) = policy else {
                    return true;
                };
                // Only an immutable policy publishes an infinite deadline.
                if v.expires_at.to_unix_millis().ok() == Some(crate::model::MAX_WIRE_INTEGER) {
                    return false;
                }
                // Reuse less than before is measured from the observation, so a
                // skipped publication cannot extend an older pointer's life.
                observation_deadline(v.observed_at, policy.ttl)
                    .is_some_and(|deadline| now < deadline.as_system_time())
            })
            .cloned()
            .map(|mut current| {
                // Forward the observation's real deadline, not the one stored
                // under a longer policy, so a receiver cannot extend it.
                if let Some(policy) = policy
                    && let Some(deadline) = observation_deadline(current.observed_at, policy.ttl)
                    && current.expires_at.as_system_time() > deadline.as_system_time()
                {
                    current.expires_at = deadline;
                }
                current
            }))
    }
    /// Page-zero owner only, after fresh revalidation. Atomically retain the
    /// immutable descriptor and advance the volatile pointer; reject length conflicts.
    /// A zero-TTL observation is returned to its waiters without a reusable hit.
    pub fn publish_current(&self, mut metadata: ObjectMetadata) -> Result<()> {
        if !self.available(&metadata.version.object.cache) {
            return Ok(());
        }
        let now = self.clock.wall_now();
        // An observation that captured the definition before an immutable origin
        // became mutable must not restore the infinite deadline.
        if let Some(bound) = self.metadata_bound(&metadata.version.object.cache, now)?
            && metadata.expires_at.as_system_time() > bound.as_system_time()
        {
            metadata.expires_at = bound;
        }
        self.publish_version(metadata.immutable())?;
        let mut s = self.state_mut();
        s.current.shift_remove(&metadata.version.object);
        if now < metadata.expires_at.as_system_time() {
            s.current.insert(
                metadata.version.object.clone(),
                CurrentVersion {
                    version: metadata.version,
                    expires_at: metadata.expires_at,
                    observed_at: ExpiresAt::from_unix_millis(
                        u64::try_from(unix_millis(now)?).map_err(|_| Error::Internal)?,
                    )
                    .map_err(|_| Error::Internal)?,
                },
            );
        }
        Ok(())
    }
    /// Drop volatile freshness on clock uncertainty, preserving version descriptors.
    pub fn invalidate_freshness(&self) -> Result<()> {
        self.state_mut().current.clear();
        Ok(())
    }
    /// Reclaim standalone catalog entries and any pointers depending on them.
    /// Page-attached descriptors follow page eviction instead; no page is removed.
    pub fn evict_metadata(&self, entries: usize) -> Result<usize> {
        let mut s = self.state_mut();
        let count = entries.min(s.metadata.len());
        for _ in 0..count {
            Self::evict_one(&mut s);
        }
        Ok(count)
    }
    /// Compare the complete mapping before removing, preserving replacement writes.
    /// Drop published pages whose cache or page key is no longer admitted,
    /// examining at most `budget` entries in age order. Idle until the keyring
    /// generation changes, then resumes each call until one pass completes.
    /// Returns the number of pages removed.
    pub fn sweep_unavailable(&self, budget: usize) -> usize {
        let generation = self.availability.key_generation();
        let (known, mut cursor) = self.key_sweep.get();
        if generation != known {
            cursor = Some(0);
        }
        let Some(after) = cursor else {
            return 0;
        };
        let (next, visited) = self
            .state_cursor()
            .walk(Walk::KeySweep, after, budget, |view| {
                Some(
                    (!self
                        .availability
                        .page(&view.page.version.object.cache, view.key_id))
                    .then(|| (view.page.clone(), view.location)),
                )
            });
        let examined = visited.len();
        self.key_sweep
            .set((generation, (examined == budget).then_some(next)));
        let stale: Vec<_> = visited.into_iter().flatten().collect();
        let removed = stale.len();
        for (page, location) in stale {
            self.remove_if_matches(&page, &location);
        }
        removed
    }
    pub fn remove_if_matches(&self, page: &PageId, location: &RecordLocation) {
        let mut s = self.state_mut();
        s.remove(page, Some(location));
    }
    pub fn snapshot(&self) -> Result<IndexSnapshot> {
        let s = self.state.borrow();
        Ok(IndexSnapshot {
            entries: s.iter().map(|view| view.into_owned()).collect(),
            metadata: s.metadata.values().cloned().collect(),
        })
    }
    /// Resumable publish-order walk for ownership refresh. Token 0 restarts at
    /// the oldest page; pass back the returned token to continue. Removals are
    /// safe omissions; a replaced page is visited again at the tail.
    pub fn snapshot_pages(&self, after: u64, limit: usize) -> (u64, Vec<(PageId, IndexedPage)>) {
        self.state_cursor()
            .walk(Walk::Ownership, after, limit, |view| {
                Some(view.into_owned())
            })
    }
    pub fn snapshot_metadata(&self) -> Vec<VersionMetadata> {
        self.state.borrow().metadata.values().cloned().collect()
    }

    /// Reject an already oversized cut without pausing writes or cloning state.
    pub(super) fn preflight_snapshot(&self, remaining: &mut usize) -> Result<()> {
        let state = self.state.borrow();
        for bytes in state
            .iter()
            .map(|view| super::checkpoint::snapshot_entry_bytes(view.metadata))
            .chain(
                state
                    .metadata
                    .values()
                    .map(super::checkpoint::snapshot_metadata_bytes),
            )
        {
            *remaining = remaining.checked_sub(bytes).ok_or(Error::Overloaded)?;
        }
        Ok(())
    }

    /// Charge borrowed descriptors before cloning any snapshot strings or vectors.
    pub(super) fn snapshot_metadata_budgeted(
        &self,
        remaining: &mut usize,
    ) -> Result<Vec<VersionMetadata>> {
        let state = self.state.borrow();
        for metadata in state.metadata.values() {
            *remaining = remaining
                .checked_sub(super::checkpoint::snapshot_metadata_bytes(metadata))
                .ok_or(Error::Overloaded)?;
        }
        Ok(state.metadata.values().cloned().collect())
    }

    /// Checkpoint walk (token 0 restarts). Each mapping is charged before it
    /// is cloned; an exhausted budget fails the whole checkpoint.
    pub(super) fn snapshot_pages_budgeted(
        &self,
        after: u64,
        limit: usize,
        remaining: &mut usize,
    ) -> Result<(u64, Vec<(PageId, IndexedPage)>)> {
        let mut over = false;
        let result =
            self.state_cursor()
                .walk(Walk::Checkpoint, after, limit, |view| {
                    match remaining
                        .checked_sub(super::checkpoint::snapshot_entry_bytes(view.metadata))
                    {
                        Some(left) => {
                            *remaining = left;
                            Some(view.into_owned())
                        }
                        None => {
                            over = true;
                            None
                        }
                    }
                });
        if over {
            return Err(Error::Overloaded);
        }
        Ok(result)
    }
    /// Install only with the matching recovered segment state before admission.
    /// Validate identity/length agreement and catalog bounds; clear all freshness.
    pub fn restore(&self, snapshot: IndexSnapshot) -> Result<()> {
        self.validate_snapshot(&snapshot)?;
        let replacement = PageTable::new(
            self.worker,
            self.metadata_capacity,
            self.availability.clone(),
            self.clock.clone(),
        );
        *replacement.retention.borrow_mut() = self.retention();
        let hash_key = self.state.borrow().hash_key;
        replacement.state.borrow_mut().set_hash_key(hash_key)?;
        replacement.set_page_capacity(self.page_capacity.get())?;
        for (p, e) in snapshot.entries {
            replacement.publish(p, e)?;
        }
        for m in snapshot.metadata {
            replacement.publish_version(m)?;
        }
        let mut restored = replacement.state.into_inner();
        let mut state = self.state_mut();
        // Reservations of the replaced arena must not match the new one.
        restored.epoch = state.epoch.wrapping_add(1);
        *state = restored;
        Ok(())
    }
    pub fn validate_snapshot(&self, snapshot: &IndexSnapshot) -> Result<()> {
        snapshot.validate_capacity(self.page_capacity.get(), self.metadata_capacity)
    }
}
impl IndexSnapshot {
    pub fn validate_capacity(&self, page_capacity: usize, metadata_capacity: usize) -> Result<()> {
        let snapshot = self;
        // Reject downsized cuts before allocating descriptor/duplicate tables.
        if snapshot.entries.len() > page_capacity || snapshot.metadata.len() > metadata_capacity {
            return Err(Error::CorruptRecord);
        }
        snapshot.validate_metadata()?;
        for m in snapshot
            .metadata
            .iter()
            .chain(snapshot.entries.iter().map(|(_, e)| &e.metadata))
        {
            PageTable::validate_descriptor(m)?;
        }
        let mut pages = IndexSet::<_, FixedHash>::default();
        let mut versions = IndexSet::<_, FixedHash>::default();
        if snapshot.entries.iter().any(|(p, _)| !pages.insert(p))
            || snapshot
                .metadata
                .iter()
                .any(|m| !versions.insert(&m.version))
        {
            return Err(Error::CorruptRecord);
        }
        Ok(())
    }
}
impl PageTable {
    pub fn segment_entries_bounded(
        &self,
        segment: SegmentId,
        budget: usize,
    ) -> Vec<(PageId, RecordLocation)> {
        self.state.borrow().segment(segment, budget)
    }
    /// Stored record bytes of every cache with stored pages.
    pub fn cache_disk_bytes(&self) -> Vec<(racer_wire::control::CacheId, u64)> {
        self.state.borrow().cache_bytes()
    }
    pub fn segment_empty(&self, segment: SegmentId) -> bool {
        self.state.borrow().segment_empty(segment)
    }
    #[cfg(test)]
    pub fn remove_cache(&self, cache: &racer_wire::control::CacheId) {
        self.remove_caches(&std::collections::HashSet::from([cache.clone()]));
    }
    /// Remove pages and metadata for every cache in `caches` in one pass over
    /// each table.
    pub fn remove_caches(&self, caches: &std::collections::HashSet<racer_wire::control::CacheId>) {
        if caches.is_empty() {
            return;
        }
        let mut s = self.state_mut();
        s.remove_caches(caches);
        s.metadata.retain(|v, _| !caches.contains(&v.object.cache));
        s.order.retain(|v| !caches.contains(&v.object.cache));
        s.current.retain(|o, _| !caches.contains(&o.cache));
    }
    fn check_length(s: &State, m: &VersionMetadata) -> Result<()> {
        if s.version(&m.version).is_some_and(|v| !v.compatible(m))
            || s.metadata.get(&m.version).is_some_and(|v| !v.compatible(m))
        {
            return Err(Error::CorruptRecord);
        }
        Ok(())
    }
    fn validate_descriptor(m: &VersionMetadata) -> Result<()> {
        if m.version.object.cache.0.is_empty()
            || m.version.object.cache.0.len() > super::MAX_ID_BYTES
            || m.version.etag.as_bytes().is_empty()
            || m.version.etag.as_bytes().len() > super::MAX_ETAG_BYTES
        {
            return Err(Error::CorruptRecord);
        }
        Ok(())
    }
    fn evict_one(s: &mut State) {
        if let Some(version) = s.order.pop_front() {
            s.metadata.shift_remove(&version);
            if s.current
                .get(&version.object)
                .is_some_and(|c| c.version == version)
            {
                s.current.shift_remove(&version.object);
            }
        }
    }
}
/// Per-worker bounded value selection, with no payload compaction.
pub struct SegmentClock {
    index: Rc<PageTable>,
    free_reserve: usize,
    budget: ReclaimBudget,
    segments: Rc<Segments>,
}

/// Per-call reactor work limits, selected by the application, not the allocator.
#[derive(Clone, Copy, Debug)]
pub struct ReclaimBudget {
    pub segment_visits: usize,
    pub mapping_removals: usize,
}

/// Bound foreground reclamation so a large disk index cannot monopolize a turn.
pub const FOREGROUND_RECLAIM_BUDGET: ReclaimBudget = ReclaimBudget {
    segment_visits: 64,
    mapping_removals: 256,
};
impl PageTable {
    /// Whether no write in flight or prefill pin keeps `segment`.
    #[cfg(test)]
    pub(crate) fn can_evict(&self, segment: SegmentId) -> bool {
        self.state.borrow().can_evict(segment)
    }
    /// Test helper: remove up to `budget` pages of an evictable `segment`.
    #[cfg(test)]
    pub(crate) fn remove_bounded(&self, segment: SegmentId, budget: usize) -> usize {
        if !self.can_evict(segment) {
            return 0;
        }
        let entries = self.segment_entries_bounded(segment, budget);
        let removed = entries.len();
        for (page, location) in entries {
            let state = self.state.borrow();
            let view = state.get(&page).expect("indexed page");
            let bytes = view
                .metadata
                .page_length_in(&page, view.page_size)
                .expect("validated indexed page");
            drop(state);
            self.retention().evicted(&page, u64::from(bytes));
            self.remove_if_matches(&page, &location);
        }
        removed
    }
}
impl SegmentClock {
    pub fn reserve(&self) -> usize {
        self.free_reserve
    }
    pub fn new(index: Rc<PageTable>, segments: Rc<Segments>, free_reserve: usize) -> Self {
        Self::with_budget(index, segments, free_reserve, FOREGROUND_RECLAIM_BUDGET)
    }
    pub fn with_budget(
        index: Rc<PageTable>,
        segments: Rc<Segments>,
        free_reserve: usize,
        budget: ReclaimBudget,
    ) -> Self {
        index.bind_segments(segments.clone(), free_reserve);
        Self {
            index,
            free_reserve,
            budget,
            segments,
        }
    }
    /// Free segments reclamation keeps ready.
    pub fn target(&self) -> usize {
        self.free_reserve
    }
    /// Free segments right now.
    pub fn free_count(&self) -> usize {
        self.segments.free_count()
    }
    /// Rank at most 64 slots before eviction. Busy segments remain Evicting until
    /// a later poll; heat cannot prevent eventual reclamation.
    pub fn reclaim_now(&self) -> Result<()> {
        self.reclaim_to(self.free_reserve)
    }
    /// Free index entries when the index is full: evict at least one more
    /// segment than is free or evicting now, chosen by the same clock as
    /// space reclaim.
    /// When nothing sealed can be evicted, the open tail is sealed and
    /// reclaimed instead (its unused bytes are recycled with it).
    pub fn reclaim_entries(&self) -> Result<()> {
        let before = self.index.state.borrow().len();
        let result = self.reclaim_one();
        if self.index.state.borrow().len() < before || !self.segments.seal_open() {
            return result;
        }
        self.reclaim_one()
    }
    fn reclaim_one(&self) -> Result<()> {
        let segments = &self.segments;
        let target = segments.free_count() + segments.evicting_count() + 1;
        self.reclaim_to(target.max(self.free_reserve))
    }
    fn reclaim_to(&self, free_reserve: usize) -> Result<()> {
        let retention = self.index.retention();
        let size = self.index.state.borrow().page_size;
        let mut evicted = Vec::new();
        let result = self.index.state_mut().reclaim(
            &self.segments,
            slots::ReclaimBudget {
                free_reserve,
                max_visits: self.budget.segment_visits,
                max_entries: self.budget.mapping_removals,
            },
            |page, metadata| {
                evicted.push((
                    page.clone(),
                    metadata.page_length_in(page, size).unwrap_or(0),
                ));
            },
        );
        for (page, bytes) in evicted {
            retention.evicted(&page, u64::from(bytes));
        }
        result
    }
}

impl State {
    /// An empty table of `slot_count` interned pages.
    fn new(slot_count: u32) -> Self {
        Self {
            arena: None,
            epoch: 0,
            slot_count,
            stored: 0,
            page_size: racer_wire::object::PageSize::DEFAULT,
            versions: IndexMap::default(),
            hash_key: KeyedState::default(),
            metadata: IndexMap::default(),
            order: VecDeque::new(),
            current: IndexMap::default(),
            pins: PrefillPins::default(),
        }
    }

    /// Whether a record cut at `size` may join the table: every stored page
    /// shares one page size, adopted while the table is empty.
    fn accepts(&self, size: racer_wire::object::PageSize) -> bool {
        self.stored == 0 || self.page_size == size
    }

    /// Stored record bytes of every live cache.
    fn cache_bytes(&self) -> Vec<(CacheId, u64)> {
        let Some(arena) = self.arena.as_ref() else {
            return Vec::new();
        };
        arena
            .caches
            .iter()
            .map(|(cache, key)| (cache.clone(), arena.disk.cache_bytes(key.idx())))
            .collect()
    }

    /// Stored pages, excluding in-flight reservations.
    fn len(&self) -> usize {
        self.stored
    }

    /// Re-key interning, rebuilding the table (startup only; see
    /// [`Self::resize`]).
    fn set_hash_key(&mut self, key: KeyedState) -> Result<()> {
        let previous = std::mem::replace(&mut self.hash_key, key);
        self.resize(self.slot_count)
            .inspect_err(|_| self.hash_key = previous)
    }

    /// Resize the slot arena, re-inserting every page in publish order.
    /// Startup only (O(pages)); in-flight reservations are refused.
    fn resize(&mut self, slot_count: u32) -> Result<()> {
        if slot_count == u32::MAX || (slot_count as usize) < self.len() {
            return Err(Error::InvalidConfiguration);
        }
        if self
            .arena
            .as_ref()
            .is_some_and(|arena| arena.disk.len() != self.stored)
        {
            return Err(Error::Overloaded);
        }
        let entries = self.drain_all();
        self.slot_count = slot_count;
        self.arena = None;
        self.epoch = self.epoch.wrapping_add(1);
        self.stored = 0;
        for (page, entry, charge) in entries {
            self.insert(page.clone(), entry)?;
            if let Some(charge) = charge {
                self.charge(&page, charge);
            }
        }
        Ok(())
    }

    /// Attach the indexed payload charge of stored `page`, replacing any
    /// previous charge. Ignored when `page` is not stored.
    fn charge(&mut self, page: &PageId, charge: Payload) {
        let Some(arena) = self.arena.as_mut() else {
            return;
        };
        let Some(slot) = arena.slots.get(page) else {
            return;
        };
        if arena.disk.get(slot).is_some() {
            arena.charges[slot.0 as usize] = Some(charge);
        }
    }

    fn drain_all(&mut self) -> Vec<(PageId, IndexedPage, Option<Payload>)> {
        let Some(arena) = self.arena.as_mut() else {
            return Vec::new();
        };
        arena.disk.age_reset(Walk::Rebuild.cursor());
        let Arena {
            disk,
            slots,
            keys,
            charges,
            ..
        } = arena;
        let entries: Vec<_> = disk
            .age_entries(Walk::Rebuild.cursor())
            .map(|(slot, view)| {
                let page = slots.key(slot).expect("interned page");
                (
                    page.clone(),
                    IndexedPage {
                        page_size: self.page_size,
                        location: view.location,
                        metadata: self.versions[&page.version].0.clone(),
                        key_id: keys[slot.0 as usize],
                    },
                    charges[slot.0 as usize].take(),
                )
            })
            .collect();
        self.versions.clear();
        entries
    }

    fn arena_mut(&mut self) -> Result<&mut Arena> {
        if self.arena.is_none() {
            self.arena = Some(Arena::new(self.slot_count, self.hash_key)?);
        }
        Ok(self.arena.as_mut().expect("initialized page table"))
    }

    fn slot(&self, page: &PageId) -> Option<(&Arena, PageSlot, EntryView)> {
        let arena = self.arena.as_ref()?;
        let slot = arena.slots.get(page)?;
        let view = arena.disk.get(slot)?;
        Some((arena, slot, view))
    }

    fn view<'a>(&'a self, arena: &'a Arena, slot: PageSlot, view: &EntryView) -> PageView<'a> {
        let page = arena.slots.key(slot).expect("interned page");
        PageView {
            page,
            page_size: self.page_size,
            location: view.location,
            metadata: &self.versions[&page.version].0,
            key_id: arena.keys[slot.0 as usize],
        }
    }

    fn get(&self, page: &PageId) -> Option<PageView<'_>> {
        let (arena, slot, view) = self.slot(page)?;
        Some(self.view(arena, slot, &view))
    }

    #[cfg(test)]
    fn location(&self, page: &PageId) -> Option<RecordLocation> {
        self.slot(page).map(|(_, _, view)| view.location)
    }

    fn contains_key(&self, page: &PageId) -> bool {
        self.slot(page).is_some()
    }

    /// Descriptor shared by the stored pages of `version`.
    fn version(&self, version: &ObjectVersion) -> Option<&VersionMetadata> {
        self.versions.get(version).map(|(metadata, _)| metadata)
    }

    #[cfg(test)]
    /// Whether no in-flight write or prefill pin keeps `segment`.
    fn can_evict(&self, segment: SegmentId) -> bool {
        self.arena.as_ref().is_none_or(|arena| {
            // Segments beyond the table have never been appended to.
            arena.disk.can_evict(segment) || segment.0 >= arena.disk.segment_count() as u64
        })
    }

    fn is_stored_pinned(&self, page: &PageId) -> bool {
        self.slot(page)
            .is_some_and(|(arena, slot, _)| arena.disk.is_pinned(slot))
    }

    fn pinned_segments(&self) -> usize {
        self.arena
            .as_ref()
            .map_or(0, |arena| arena.disk.pinned_segments())
    }

    fn release_prefill(&mut self, prefill: &PrefillId) {
        let unpinned = self.pins.remove_prefill(prefill);
        let Some(arena) = self.arena.as_mut() else {
            return;
        };
        for page in unpinned {
            if let Some(slot) = arena.slots.get(&page)
                && arena.disk.get(slot).is_some()
            {
                let _ = arena.disk.set_pinned(slot, false);
            }
        }
    }

    fn intern(&mut self, page: &PageId) -> Result<(PageSlot, slots::CacheKey)> {
        let arena = self.arena_mut()?;
        let cache = arena
            .caches
            .add(&mut arena.disk, &page.version.object.cache)
            .map_err(|_| Error::Overloaded)?;
        let slot = arena.slots.intern(page).map_err(|_| Error::Overloaded)?;
        Ok((slot, cache))
    }

    /// Reserve a publication of `page`. `Overloaded` when the slot arena or
    /// cache table is full, `Busy` when `page` is already being written.
    fn reserve(&mut self, page: &PageId) -> Result<Reservation> {
        let (slot, cache) = self.intern(page)?;
        let epoch = self.epoch;
        let arena = self.arena.as_mut().expect("initialized page table");
        match arena.disk.reserve(slot, cache) {
            Ok(ticket) => Ok(Reservation {
                epoch,
                slot,
                stage: Stage::Reserved(ticket),
            }),
            Err(error) => {
                arena.slots.release_unused(&arena.disk, slot);
                Err(error.into())
            }
        }
    }

    /// Append `length` bytes for `reservation`. On error the reservation is
    /// unchanged and may be retried.
    fn append(
        &mut self,
        page: &PageId,
        reservation: &mut Reservation,
        segments: &Segments,
        length: usize,
    ) -> Result<(page_alloc::SegmentLease, RecordLocation)> {
        if reservation.epoch != self.epoch {
            return Err(Error::Unavailable);
        }
        let pinned = self.pins.contains(page);
        let disk = &mut self.arena.as_mut().expect("reserved arena").disk;
        disk.ensure_segments(segments.count())?;
        let Stage::Reserved(ticket) = std::mem::replace(&mut reservation.stage, Stage::Taken)
        else {
            return Err(Error::InvalidConfiguration);
        };
        match disk.append_mode(segments, ticket, length, pinned) {
            Ok((lease, writing)) => {
                let location = writing.location();
                reservation.stage = Stage::Writing(writing);
                Ok((lease, location))
            }
            Err((ticket, error)) => {
                reservation.stage = Stage::Reserved(ticket);
                Err(error.into())
            }
        }
    }

    /// Free what an unpublished reservation holds: the slot reservation or
    /// in-flight write, its interned slot, and any cache that finished
    /// draining. A reservation of a replaced arena holds nothing here.
    fn release(&mut self, reservation: Reservation) {
        if reservation.epoch != self.epoch {
            return;
        }
        let Some(arena) = self.arena.as_mut() else {
            return;
        };
        match reservation.stage {
            Stage::Reserved(ticket) => arena.disk.cancel(ticket),
            Stage::Writing(writing) => arena.disk.write_failed(writing),
            Stage::Taken => {}
        }
        arena.slots.release_unused(&arena.disk, reservation.slot);
        self.settle();
    }

    /// Publish a written reservation. Returns `Ok(false)` without change when
    /// its cache was removed or the table was rebuilt meanwhile.
    fn publish(
        &mut self,
        reservation: Reservation,
        page: &PageId,
        entry: IndexedPage,
    ) -> Result<bool> {
        let IndexedPage {
            page_size,
            location,
            metadata,
            key_id,
        } = entry;
        if !self.accepts(page_size) {
            self.release(reservation);
            return Err(Error::InvalidRequest);
        }
        let same = reservation.epoch == self.epoch
            && self.arena.as_ref().and_then(|arena| arena.slots.get(page))
                == Some(reservation.slot);
        if !same || reservation.location() != Some(location) {
            self.release(reservation);
            return if same {
                Err(Error::InvalidConfiguration)
            } else {
                Ok(false)
            };
        }
        let Reservation { slot, stage, .. } = reservation;
        let Stage::Writing(writing) = stage else {
            unreachable!("a reservation with a location is writing");
        };
        let arena = self.arena.as_mut().expect("initialized page table");
        let written = arena.disk.write_complete(writing);
        let replaced = match arena.disk.publish(written) {
            Ok(replaced) => replaced,
            Err(page_alloc::Error::Stale) => {
                arena.slots.release_unused(&arena.disk, slot);
                self.settle();
                return Ok(false);
            }
            Err(error) => {
                arena.slots.release_unused(&arena.disk, slot);
                return Err(error.into());
            }
        };
        arena.keys[slot.0 as usize] = key_id;
        self.page_size = page_size;
        if replaced.is_none() {
            self.stored += 1;
            self.versions
                .entry(page.version.clone())
                .or_insert_with(|| (metadata, 0))
                .1 += 1;
        }
        if self.pins.contains(page) {
            arena.disk.set_pinned(slot, true).map_err(Error::from)?;
            self.pins.mark_stored(page);
        }
        Ok(true)
    }

    /// Store `entry` at its already validated location, replacing any
    /// record of `page` (which moves to the publish-order tail). `Overloaded`
    /// when the slot arena or the cache table is full; nothing changes on error.
    fn insert(&mut self, page: PageId, entry: IndexedPage) -> Result<()> {
        let IndexedPage {
            page_size,
            location,
            metadata,
            key_id,
        } = entry;
        if !self.accepts(page_size) {
            return Err(Error::InvalidRequest);
        }
        let (slot, cache) = self.intern(&page)?;
        let arena = self.arena.as_mut().expect("initialized page table");
        let placed = arena.disk.place(
            slot,
            cache,
            location.segment,
            location.generation,
            location.extent,
        );
        let replaced = match placed {
            Ok(replaced) => replaced,
            Err(error) => {
                arena.slots.release_unused(&arena.disk, slot);
                return Err(error.into());
            }
        };
        arena.keys[slot.0 as usize] = key_id;
        self.page_size = page_size;
        if replaced.is_none() {
            self.stored += 1;
            self.versions
                .entry(page.version.clone())
                .or_insert_with(|| (metadata, 0))
                .1 += 1;
        }
        if self.pins.contains(&page) {
            arena.disk.set_pinned(slot, true).map_err(Error::from)?;
            self.pins.mark_stored(&page);
        }
        Ok(())
    }

    fn forget(
        versions: &mut IndexMap<ObjectVersion, (VersionMetadata, usize), FixedHash>,
        pins: &mut PrefillPins,
        arena: &mut Arena,
        slot: PageSlot,
    ) {
        arena.charges[slot.0 as usize] = None;
        let page = arena.slots.key(slot).expect("interned page").clone();
        pins.purge_page(&page);
        if let Some((_, count)) = versions.get_mut(&page.version) {
            *count -= 1;
            if *count == 0 {
                versions.shift_remove(&page.version);
            }
        }
        arena.slots.release_unused(&arena.disk, slot);
    }

    /// Remove `page` (only when stored at `expected`, if given).
    fn remove(&mut self, page: &PageId, expected: Option<&RecordLocation>) -> bool {
        let Some(arena) = self.arena.as_mut() else {
            return false;
        };
        let Some(slot) = arena.slots.get(page) else {
            return false;
        };
        if arena.disk.get(slot).is_none() {
            return false;
        }
        let removed = match expected {
            Some(expected) => arena.disk.remove_if(slot, expected),
            None => arena.disk.remove(slot),
        };
        if removed.is_none() {
            return false;
        }
        self.stored -= 1;
        Self::forget(&mut self.versions, &mut self.pins, arena, slot);
        true
    }

    /// Remove every page of `caches` (cache lists only; no full scan). A
    /// cache with writes in flight finishes draining when they end.
    fn remove_caches<'a>(&mut self, caches: impl IntoIterator<Item = &'a CacheId>) {
        let removed_caches: Vec<CacheId> = caches.into_iter().cloned().collect();
        if !removed_caches.is_empty() {
            let purge: Vec<PageId> = self
                .pins
                .by_page
                .keys()
                .filter(|p| removed_caches.contains(&p.version.object.cache))
                .cloned()
                .collect();
            for page in purge {
                self.pins.purge_page(&page);
            }
        }
        let Some(arena) = self.arena.as_mut() else {
            return;
        };
        let mut any = false;
        for cache in &removed_caches {
            any |= arena.caches.remove(cache);
        }
        if any {
            self.settle();
        }
    }

    fn settle(&mut self) {
        let Some(arena) = self.arena.as_mut() else {
            return;
        };
        if arena.caches.draining() == 0 {
            return;
        }
        let mut removed = Vec::new();
        arena
            .caches
            .drain(&mut arena.disk, usize::MAX, |slot, _| removed.push(slot));
        self.stored -= removed.len();
        for slot in removed {
            Self::forget(&mut self.versions, &mut self.pins, arena, slot);
        }
    }

    /// Record a read of `page`, heating its segment.
    fn touch(&mut self, page: &PageId) {
        if let Some(arena) = self.arena.as_mut()
            && let Some(slot) = arena.slots.get(page)
        {
            arena.disk.touch(slot);
        }
    }

    /// Every stored page, in slot order.
    fn iter(&self) -> impl Iterator<Item = PageView<'_>> {
        self.arena.iter().flat_map(move |arena| {
            arena
                .disk
                .iter()
                .map(move |(slot, view)| self.view(arena, slot, &view))
        })
    }

    /// Resume `walk` in publish order. Token 0 restarts at the oldest page;
    /// any other token continues where the previous call stopped. `visit`
    /// sees each page until it returns `None` or `limit` pages were seen;
    /// those are consumed. Returns a nonzero token after progress, or `token`
    /// unchanged when nothing was consumed.
    fn walk<T>(
        &mut self,
        walk: Walk,
        token: u64,
        limit: usize,
        mut visit: impl FnMut(PageView<'_>) -> Option<T>,
    ) -> (u64, Vec<T>) {
        let cursor = walk.cursor();
        let Some(arena) = self.arena.as_mut() else {
            return (token, Vec::new());
        };
        if token == 0 {
            arena.disk.age_reset(cursor);
        }
        let arena = self.arena.as_ref().expect("initialized page table");
        let mut last = None;
        let mut out = Vec::new();
        for (slot, view) in arena.disk.age_entries(cursor).take(limit) {
            let Some(item) = visit(self.view(arena, slot, &view)) else {
                break;
            };
            out.push(item);
            last = Some(slot);
        }
        let Some(last) = last else {
            return (token, out);
        };
        self.arena
            .as_mut()
            .expect("initialized page table")
            .disk
            .age_seek(cursor, last)
            .expect("walked page is stored");
        (token.saturating_add(out.len() as u64).max(1), out)
    }

    /// Run the segment clock ([`Slots::reclaim`]) until
    /// `budget.free_reserve` segments are free or the budget is spent. The
    /// coldest visited segment is evicted first. A segment with a write in
    /// flight is never evicted. `evicted` sees each removed page before it is
    /// forgotten.
    fn reclaim(
        &mut self,
        segments: &Segments,
        budget: slots::ReclaimBudget,
        mut evicted: impl FnMut(&PageId, &VersionMetadata),
    ) -> Result<()> {
        self.arena_mut()?;
        let arena = self.arena.as_mut().expect("initialized page table");
        arena.disk.ensure_segments(segments.count())?;
        let mut removed = Vec::new();
        let result = arena
            .disk
            .reclaim(segments, budget, |slot, _| removed.push(slot));
        self.stored -= removed.len();
        for slot in removed {
            let page = arena.slots.key(slot).expect("interned page");
            evicted(page, &self.versions[&page.version].0);
            Self::forget(&mut self.versions, &mut self.pins, arena, slot);
        }
        self.settle();
        result.map_err(Into::into)
    }

    /// Up to `budget` stored pages of `segment`.
    fn segment(&self, segment: SegmentId, budget: usize) -> Vec<(PageId, RecordLocation)> {
        let Some(arena) = self.arena.as_ref() else {
            return Vec::new();
        };
        arena
            .disk
            .segment_entries(segment)
            .take(budget)
            .map(|(slot, view)| {
                (
                    arena.slots.key(slot).expect("interned page").clone(),
                    view.location,
                )
            })
            .collect()
    }

    fn segment_empty(&self, segment: SegmentId) -> bool {
        self.arena
            .as_ref()
            .is_none_or(|arena| arena.disk.segment_usage(segment).0 == 0)
    }

    #[cfg(test)]
    fn check(&self) {
        let Some(arena) = self.arena.as_ref() else {
            return;
        };
        assert_eq!(arena.slots.len(), arena.disk.len());
        assert_eq!(self.stored, arena.disk.iter().count());
        let mut counts: IndexMap<&ObjectVersion, usize, FixedHash> = IndexMap::default();
        for view in self.iter() {
            *counts.entry(&view.page.version).or_default() += 1;
        }
        assert_eq!(counts.len(), self.versions.len());
        for (version, count) in counts {
            assert_eq!(self.versions[version].1, count);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::CacheKey;
    use crate::model::StrongEtag;
    use page_alloc::Extent;
    use page_alloc::Generation;
    use racer_wire::control::CacheId;

    fn segments(bytes: u64, count: usize) -> Segments {
        let s = Segments::new(bytes);
        s.configure(
            bytes * count as u64,
            count,
            page_alloc::Alignment::new(512, 512, 512).unwrap(),
        )
        .unwrap();
        s
    }
    #[test]
    fn busy_victim_waits_and_clock_makes_progress() {
        let env = racer_io::Env::host();
        let segments = Rc::new(segments(512, 2));
        let held = segments.append(512).unwrap();
        drop(segments.append(512).unwrap());
        let clock = SegmentClock::new(
            Rc::new(PageTable::new(
                WorkerId(0),
                1,
                crate::test_support::availability(&env),
                racer_io::Clock::host(),
            )),
            segments.clone(),
            2,
        );
        assert_eq!(clock.reclaim_now(), Err(Error::Overloaded));
        assert_eq!(segments.free_count(), 1);
        drop(held);
        clock.reclaim_now().unwrap();
        assert_eq!(segments.free_count(), 2);
    }

    #[test]
    fn caller_selected_zero_budget_preserves_allocations_and_index() {
        let env = racer_io::Env::host();
        let segments = Rc::new(segments(512, 2));
        drop(segments.append(512).unwrap());
        let index = Rc::new(index(&env, 1));
        let clock = SegmentClock::with_budget(
            index,
            segments.clone(),
            2,
            ReclaimBudget {
                segment_visits: 0,
                mapping_removals: 0,
            },
        );
        assert_eq!(clock.reclaim_now(), Err(Error::Overloaded));
        assert_eq!(segments.free_count(), 1);
        assert_eq!(
            segments.state(SegmentId(0)).unwrap(),
            page_alloc::SegmentState::Sealed
        );
    }
    fn index(env: &racer_io::Env, capacity: usize) -> PageTable {
        PageTable::new(
            WorkerId(0),
            capacity,
            crate::test_support::availability(env),
            env.ctx.clock.clone(),
        )
    }
    fn descriptor(etag: &str, length: u64) -> VersionMetadata {
        VersionMetadata {
            content_type: None,
            version: ObjectVersion {
                object: ObjectId {
                    cache: CacheId(crate::test_support::security::CACHE.into()),
                    key: CacheKey([0; 32]),
                },
                etag: StrongEtag::test_value(etag),
            },
            length,
        }
    }
    fn indexed(metadata: VersionMetadata, segment: u64) -> (PageId, IndexedPage) {
        (
            PageId {
                version: metadata.version.clone(),
                number: crate::model::PageNumber(0),
            },
            IndexedPage {
                page_size: racer_wire::object::PageSize::DEFAULT,
                metadata,
                key_id: crate::model::key_id_from_generation(1, 1).unwrap(),
                location: RecordLocation {
                    segment: SegmentId(segment),
                    generation: Generation(1),
                    extent: Extent::new(segment * 1024, 512).unwrap(),
                },
            },
        )
    }
    /// An unheld page for capacity probes.
    fn probe() -> PageId {
        indexed(descriptor("probe", 17), 0).0
    }
    #[test]
    fn page_ticket_publishes_appended_write_and_cancellation_releases_everything() {
        use std::future::Future;
        let env = racer_io::Env::host();
        let segments = Rc::new(segments(1024, 2));
        let index = Rc::new(index(&env, 8));
        index.set_page_capacity(1).unwrap();
        let _clock = SegmentClock::new(index.clone(), segments.clone(), 1);
        let (page, entry) = indexed(descriptor("a", 17), 0);
        let persist = {
            let (index, segments, page) = (index.clone(), segments.clone(), page.clone());
            async move {
                let mut ticket = index.reserve_page_for(&page)?;
                let (_lease, location) = ticket.append(&page, &segments, 512)?;
                std::future::pending::<()>().await; // the disk write never completes
                ticket.publish(page, IndexedPage { location, ..entry })
            }
        };
        let mut persist = Box::pin(persist);
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(persist.as_mut().poll(&mut context).is_pending());
        let written = SegmentId(0);
        assert!(!index.can_evict(written));
        assert_eq!(index.preflight_capacity(&probe()), Err(Error::Overloaded));
        drop(persist);
        assert!(index.can_evict(written));
        assert_eq!(index.reserved.get(), 0);
        index.preflight_capacity(&probe()).unwrap();
        assert!(index.lookup(&page).unwrap().is_none());
        index.state.borrow().check();
        // A location other than the appended one is refused and releases the ticket.
        let mut ticket = index.reserve_page_for(&page).unwrap();
        let (lease, location) = ticket.append(&page, &segments, 512).unwrap();
        drop(lease);
        let mut wrong = location;
        wrong.generation = Generation(location.generation.0 + 1);
        let (_, entry) = indexed(descriptor("a", 17), 0);
        assert_eq!(
            ticket.publish(
                page.clone(),
                IndexedPage {
                    page_size: racer_wire::object::PageSize::DEFAULT,
                    location: wrong,
                    ..entry.clone()
                }
            ),
            Err(Error::InvalidConfiguration)
        );
        assert_eq!(index.reserved.get(), 0);
        assert!(index.can_evict(location.segment));
        // The same steps publish the appended location.
        let mut ticket = index.reserve_page_for(&page).unwrap();
        let (lease, location) = ticket.append(&page, &segments, 512).unwrap();
        drop(lease);
        assert_eq!(
            index.reserve_page_for(&probe()).err(),
            Some(Error::Overloaded)
        );
        ticket
            .publish(
                page.clone(),
                IndexedPage {
                    page_size: racer_wire::object::PageSize::DEFAULT,
                    location,
                    ..entry
                },
            )
            .unwrap();
        assert_eq!(index.lookup(&page).unwrap().unwrap().location, location);
        assert!(index.can_evict(location.segment));
        index.state.borrow().check();
    }
    #[test]
    fn disk_observability_index_lifecycle_and_victims() {
        let env = racer_io::Env::host();
        let index = Rc::new(index(&env, 4));
        index.set_page_capacity(1).unwrap();
        let retention = index.retention();
        let (page, entry) = indexed(descriptor("metrics", 17), 0);
        index.publish(page.clone(), entry.clone()).unwrap();
        assert_eq!(retention.snapshot().indexed_payload_bytes, 17);
        index.publish(page.clone(), entry.clone()).unwrap();
        index.restore(index.snapshot().unwrap()).unwrap();
        assert_eq!(retention.snapshot().indexed_payload_bytes, 17);
        assert_eq!(
            retention.snapshot().disk[0].published_pages,
            0,
            "restore is not writer publication"
        );
        let (other, other_entry) = indexed(descriptor("other", 3), 1);
        assert_eq!(
            index.publish(other.clone(), other_entry.clone()),
            Err(Error::Overloaded)
        );
        assert_eq!(retention.snapshot().indexed_payload_bytes, 17);
        retention.set_ownership(Rc::new(|_| true));
        // A full index never evicts a single page; segment reclaim frees space.
        assert!(matches!(
            index.reserve_page_for(&other),
            Err(Error::Overloaded)
        ));
        index.remove_if_matches(&page, &entry.location);
        assert_eq!(retention.snapshot().indexed_payload_bytes, 0);
        index.publish(other.clone(), other_entry.clone()).unwrap();
        retention.set_ownership(Rc::new(|_| false));
        assert_eq!(index.remove_bounded(SegmentId(1), 1), 1);
        assert_eq!(index.remove_bounded(SegmentId(1), 1), 0);
        assert_eq!(retention.snapshot().disk[0].segment_evicted_pages, 1);
        assert_eq!(
            retention.snapshot().disk[0].segment_evicted_payload_bytes,
            3
        );
        index.publish(other.clone(), other_entry.clone()).unwrap();
        index.remove_if_matches(&other, &entry.location);
        assert_eq!(retention.snapshot().indexed_payload_bytes, 3);
        index.remove_cache(&other.version.object.cache);
        assert_eq!(retention.snapshot().indexed_payload_bytes, 0);
        assert_eq!(retention.snapshot().disk[0].segment_evicted_pages, 1);
        index.publish(page, entry).unwrap();
        drop(index);
        assert_eq!(retention.snapshot().indexed_payload_bytes, 0);
    }
    #[test]
    fn content_type_is_immutable_including_absence() {
        let env = racer_io::Env::host();
        let untyped = descriptor("v1", 3);
        let mut typed = untyped.clone();
        typed.content_type = Some(crate::model::ContentType::parse(b"text/plain").unwrap());
        for (first, second) in [(untyped.clone(), typed.clone()), (typed.clone(), untyped)] {
            let index = index(&env, 8);
            index.publish_version(first.clone()).unwrap();
            assert_eq!(index.publish_version(second), Err(Error::CorruptRecord));
            index.publish_version(first.clone()).unwrap();
            assert_eq!(index.version(&first.version).unwrap(), Some(first.clone()));
            assert_eq!(first.for_pin().content_type, first.content_type);
            let mut conflict = typed.clone();
            conflict.content_type = Some(crate::model::ContentType::parse(b"text/html").unwrap());
            assert_eq!(index.publish_version(conflict), Err(Error::CorruptRecord));
        }
    }
    #[test]
    fn segment_clock_evicts_the_coldest_segment_whatever_its_owner() {
        let env = racer_io::Env::host();
        let segments = Rc::new(segments(1024, 3));
        for _ in 0..3 {
            drop(segments.append(1024).unwrap());
        }
        let index = Rc::new(index(&env, 8));
        let (owned, owned_entry) = indexed(descriptor("owned", 100), 0);
        let (hot, hot_entry) = indexed(descriptor("hot", 100), 1);
        let (warm, warm_entry) = indexed(descriptor("warm", 100), 2);
        let owner = owned.clone();
        index
            .retention()
            .set_ownership(Rc::new(move |page| page == &owner));
        for (page, entry) in [
            (owned.clone(), owned_entry),
            (hot.clone(), hot_entry),
            (warm.clone(), warm_entry),
        ] {
            index.publish(page, entry).unwrap();
        }
        for _ in 0..4 {
            index.touch(&hot);
        }
        index.touch(&warm);
        // Ownership no longer protects a page: the coldest segment goes first.
        let clock = SegmentClock::new(index.clone(), segments.clone(), 1);
        clock.reclaim_now().unwrap();
        assert!(index.lookup(&owned).unwrap().is_none());
        assert!(index.lookup(&hot).unwrap().is_some());
        assert!(index.lookup(&warm).unwrap().is_some());
        let clock = SegmentClock::new(index.clone(), segments.clone(), 2);
        clock.reclaim_now().unwrap();
        assert!(index.lookup(&warm).unwrap().is_none());
        assert!(index.lookup(&hot).unwrap().is_some());
    }
    #[test]
    fn segment_clock_removes_at_most_its_mapping_budget_per_turn() {
        let env = racer_io::Env::host();
        let segments = Rc::new(segments(1024, 2));
        for _ in 0..2 {
            drop(segments.append(1024).unwrap());
        }
        let index = Rc::new(index(&env, 512));
        for i in 0..257 {
            let (page, entry) = indexed(descriptor(&format!("extra{i}"), 17), 0);
            index.publish(page, entry).unwrap();
        }
        let clock = SegmentClock::new(index.clone(), segments.clone(), 1);
        assert_eq!(clock.reclaim_now(), Err(Error::Overloaded));
        assert_eq!(index.snapshot().unwrap().entries.len(), 1);
        clock.reclaim_now().unwrap();
        assert!(index.snapshot().unwrap().entries.is_empty());
    }
    #[test]
    fn sealed_unpublished_write_is_not_a_victim() {
        let env = racer_io::Env::host();
        let segments = Rc::new(segments(1024, 3));
        let index = Rc::new(index(&env, 4));
        let (published, entry) = indexed(descriptor("published", 17), 0);
        drop(segments.append(1024).unwrap());
        index.publish(published.clone(), entry).unwrap();
        index.touch(&published);
        let (page, entry) = indexed(descriptor("completed", 17), 1);
        let (other, _) = indexed(descriptor("other", 17), 2);
        let mut ticket = index.reserve_page_for(&page).unwrap();
        let (write, location) = ticket.append(&page, &segments, 1024).unwrap();
        let mut other_ticket = index.reserve_page_for(&other).unwrap();
        let (other_write, _) = other_ticket.append(&other, &segments, 1024).unwrap();
        let clock = SegmentClock::new(index.clone(), segments.clone(), 1);
        clock.reclaim_now().unwrap();
        assert!(index.lookup(&published).unwrap().is_none());
        assert_eq!(
            segments.state(write.id()),
            Ok(page_alloc::SegmentState::Sealed)
        );
        segments
            .validate(write.id(), write.generation(), &location.extent)
            .unwrap();
        ticket
            .publish(page.clone(), IndexedPage { location, ..entry })
            .unwrap();
        drop(write);
        assert!(index.lookup(&page).unwrap().is_some());
        drop(other_ticket);
        drop(other_write);
    }
    #[test]
    fn metadata_only_checkpoint_preserves_empty_and_old_versions_without_freshness() {
        let snapshot = IndexSnapshot {
            entries: vec![],
            metadata: vec![descriptor("old", 17), descriptor("new", 0)],
        };
        assert_eq!(snapshot.validate_metadata(), Ok(()));
        assert_eq!(snapshot.metadata[0].for_pin().length, 17);
        assert_eq!(snapshot.metadata[1].for_pin().length, 0);
        assert_eq!(
            snapshot.metadata[0].for_pin().expires_at.as_system_time(),
            std::time::UNIX_EPOCH
        );
    }
    #[test]
    fn checkpoint_rejects_two_lengths_for_one_version() {
        let first = descriptor("v1", 17);
        let conflicting = VersionMetadata {
            length: 18,
            ..first.clone()
        };
        let snapshot = IndexSnapshot {
            entries: vec![],
            metadata: vec![first, conflicting],
        };
        assert_eq!(snapshot.validate_metadata(), Err(Error::CorruptRecord));
    }
    #[test]
    fn catalog_eviction_preserves_pages_and_conditional_removal_preserves_replacement() {
        let env = racer_io::Env::host();
        let index = index(&env, 1);
        index.set_page_capacity(1).unwrap();
        let (page, old) = indexed(descriptor("old", 17), 0);
        index.publish_version(old.metadata.clone()).unwrap();
        index.publish(page.clone(), old.clone()).unwrap();
        index.publish_version(descriptor("new", 0)).unwrap();
        assert_eq!(index.version(&page.version).unwrap().unwrap().length, 17);
        let (_, replacement) = indexed(old.metadata.clone(), 1);
        index.publish(page.clone(), replacement.clone()).unwrap();
        assert!(index.segment_empty(SegmentId(0)));
        index.remove_if_matches(&page, &old.location);
        assert_eq!(
            index.lookup(&page).unwrap().unwrap().location,
            replacement.location
        );
        let (other, entry) = indexed(descriptor("other", 1), 2);
        assert_eq!(index.publish(other, entry), Err(Error::Overloaded));
        index.remove_if_matches(&page, &replacement.location);
        assert!(index.version(&page.version).unwrap().is_none());
    }
    #[test]
    fn capacity_preflight_allows_replacement_and_reopens_only_after_removal() {
        let env = racer_io::Env::host();
        let index = index(&env, 1);
        index.set_page_capacity(1).unwrap();
        let (page, entry) = indexed(descriptor("first", 17), 0);
        let (other, other_entry) = indexed(descriptor("other", 17), 1);
        assert_eq!(index.preflight_capacity(&page), Ok(()));
        assert_eq!(index.preflight_capacity(&other), Ok(()));
        assert!(index.snapshot().unwrap().entries.is_empty());
        index.publish(page.clone(), entry.clone()).unwrap();
        assert_eq!(index.preflight_capacity(&page), Ok(()));
        assert_eq!(index.preflight_capacity(&other), Err(Error::Overloaded));
        assert_eq!(
            index.publish(other.clone(), other_entry.clone()),
            Err(Error::Overloaded)
        );
        let (_, replacement) = indexed(entry.metadata, 2);
        index.publish(page.clone(), replacement.clone()).unwrap();
        assert_eq!(
            index.lookup(&page).unwrap().unwrap().location,
            replacement.location
        );
        assert_eq!(index.preflight_capacity(&other), Err(Error::Overloaded));
        index.remove_if_matches(&page, &replacement.location);
        assert_eq!(index.preflight_capacity(&other), Ok(()));
        index.publish(other, other_entry).unwrap();
    }
    #[test]
    fn restore_is_atomic_and_drops_freshness() {
        let env = racer_io::Env::host();
        let index = index(&env, 2);
        let m = descriptor("v1", 17);
        let mut current = m.for_pin();
        current.expires_at = crate::model::ExpiresAt::from_unix_millis(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64
                + 60_000,
        )
        .unwrap();
        index.publish_current(current).unwrap();
        assert!(index.current(&m.version.object).unwrap().is_some());
        let bad = IndexSnapshot {
            entries: vec![],
            metadata: vec![
                m.clone(),
                VersionMetadata {
                    content_type: None,
                    length: 99,
                    ..m.clone()
                },
            ],
        };
        assert_eq!(index.restore(bad), Err(Error::CorruptRecord));
        assert!(index.current(&m.version.object).unwrap().is_some());
        let snapshot = index.snapshot().unwrap();
        index.restore(snapshot).unwrap();
        assert!(index.current(&m.version.object).unwrap().is_none());
        assert_eq!(index.version(&m.version).unwrap(), Some(m));
    }

    #[test]
    fn mutable_origin_policy_rebounds_immutable_freshness() {
        use racer_wire::control::AzureContainerUrl;
        use racer_wire::control::AzureCredential;
        use racer_wire::control::CacheMode;
        use racer_wire::control::DEFAULT_ORIGIN_METADATA_TTL;
        use racer_wire::control::OriginDefinition;

        let env = racer_io::Env::host();
        let cache = CacheId(crate::test_support::security::CACHE.into());
        let availability = crate::test_support::availability(&env);
        let publish = |immutable| {
            availability.publish_definitions(
                &env,
                vec![crate::control::test_cache_definition(
                    cache.clone(),
                    "origin",
                    CacheMode::Cached,
                    Some(OriginDefinition {
                        metadata_immutable: immutable,
                        ..OriginDefinition::azure(
                            AzureContainerUrl::parse("https://acct.blob.core.windows.net/models")
                                .unwrap(),
                            AzureCredential::Anonymous,
                        )
                    }),
                )],
            );
        };
        let infinite = || crate::model::ObjectMetadata {
            expires_at: crate::model::ExpiresAt::from_unix_millis(crate::model::MAX_WIRE_INTEGER)
                .unwrap(),
            ..descriptor("v1", 17).for_pin()
        };

        publish(true);
        let index = PageTable::new(WorkerId(0), 4, availability.clone(), env.ctx.clock.clone());
        let m = descriptor("v1", 17);
        index.publish_current(infinite()).unwrap();
        assert!(index.current(&m.version.object).unwrap().is_some());

        publish(false);
        assert!(index.current(&m.version.object).unwrap().is_none());
        assert_eq!(index.version(&m.version).unwrap(), Some(m.clone()));

        // An observation started under the old policy must not restore the
        // infinite deadline after the definition became mutable.
        index.publish_current(infinite()).unwrap();
        let current = index.current(&m.version.object).unwrap().unwrap();
        assert!(
            current.expires_at.as_system_time() <= SystemTime::now() + DEFAULT_ORIGIN_METADATA_TTL
        );
    }

    #[test]
    fn mutable_origin_freshness_is_measured_from_the_observation() {
        use racer_wire::control::AzureContainerUrl;
        use racer_wire::control::AzureCredential;
        use racer_wire::control::CacheMode;
        use racer_wire::control::OriginDefinition;
        use std::time::Duration;

        let env = racer_io::Env::host();
        let cache = CacheId(crate::test_support::security::CACHE.into());
        let availability = crate::test_support::availability(&env);
        availability.publish_definitions(
            &env,
            vec![crate::control::test_cache_definition(
                cache.clone(),
                "origin",
                CacheMode::Cached,
                Some(OriginDefinition {
                    metadata_ttl: Duration::from_secs(5),
                    ..OriginDefinition::azure(
                        AzureContainerUrl::parse("https://acct.blob.core.windows.net/models")
                            .unwrap(),
                        AzureCredential::Anonymous,
                    )
                }),
            )],
        );
        let index = PageTable::new(WorkerId(0), 4, availability.clone(), env.ctx.clock.clone());
        let m = descriptor("v1", 17);
        let now = unix_millis(env.ctx.clock.wall_now()).unwrap() as u64;
        let pointer = |observed_secs_ago: u64| CurrentVersion {
            version: m.version.clone(),
            expires_at: ExpiresAt::from_unix_millis(now + 3_600_000).unwrap(),
            observed_at: ExpiresAt::from_unix_millis(now - observed_secs_ago * 1000).unwrap(),
        };

        // A pointer published under a longer TTL, which a skipped publication
        // never rebounded, is stale by age even though its deadline is ahead.
        index
            .state
            .borrow_mut()
            .current
            .insert(m.version.object.clone(), pointer(10));
        assert!(index.current(&m.version.object).unwrap().is_none());
        index
            .state
            .borrow_mut()
            .current
            .insert(m.version.object.clone(), pointer(1));
        let current = index.current(&m.version.object).unwrap().unwrap();
        assert!(current.expires_at.as_system_time() <= SystemTime::now() + Duration::from_secs(4));

        // A forwarded copy carries the observation's deadline, so a second
        // catalog cannot extend it from receipt time.
        let forwarded = current
            .resolve(&m, env.ctx.clock.wall_now())
            .unwrap()
            .unwrap();
        let second = PageTable::new(WorkerId(1), 4, availability.clone(), env.ctx.clock.clone());
        second.publish_current(forwarded).unwrap();
        let received = second.current(&m.version.object).unwrap().unwrap();
        assert!(received.expires_at.as_system_time() <= SystemTime::now() + Duration::from_secs(4));
    }
}

#[cfg(test)]
mod accounting_tests {
    use super::*;
    use crate::model::{CacheKey, StrongEtag};
    use page_alloc::Extent;
    use page_alloc::Generation;
    use racer_wire::control::CacheId;

    const PAGE: u64 = crate::model::PAGE_BYTES;

    /// Cache ids are UUIDs; derive a stable one from a short test name.
    fn cache(name: &str) -> CacheId {
        let digit = (b'a' + name.as_bytes()[0] % 6) as char;
        let d = digit.to_string().repeat(12);
        CacheId(format!(
            "{}-{}-4{}-8{}-{d}",
            &d[..8],
            &d[..4],
            &d[..3],
            &d[..3]
        ))
    }

    /// Record bytes of each test page.
    const RECORD: u64 = 512;

    fn index(env: &racer_io::Env, pages: usize, caches: &[&str]) -> Rc<PageTable> {
        let index = Rc::new(PageTable::new(
            WorkerId(0),
            64,
            crate::test_support::availability_for(
                env,
                caches.iter().map(|name| cache(name)).collect(),
            ),
            racer_io::Clock::host(),
        ));
        index.set_page_capacity(pages).unwrap();
        index
    }

    /// Stored record bytes the index counts for `cache`.
    fn resident(index: &PageTable, cache: &CacheId) -> u64 {
        index
            .cache_disk_bytes()
            .into_iter()
            .find(|(id, _)| id == cache)
            .map_or(0, |(_, bytes)| bytes)
    }

    /// One full-size page of `cache` recorded in `segment`.
    fn page(cache_name: &str, etag: &str, segment: u64) -> (PageId, IndexedPage) {
        let metadata = VersionMetadata {
            content_type: None,
            version: ObjectVersion {
                object: ObjectId {
                    cache: cache(cache_name),
                    key: CacheKey([0; 32]),
                },
                etag: StrongEtag::test_value(etag),
            },
            length: PAGE,
        };
        (
            PageId {
                version: metadata.version.clone(),
                number: crate::model::PageNumber(0),
            },
            IndexedPage {
                page_size: racer_wire::object::PageSize::DEFAULT,
                metadata,
                key_id: crate::model::key_id_from_generation(1, 1).unwrap(),
                location: RecordLocation {
                    segment: SegmentId(segment),
                    generation: Generation(1),
                    extent: Extent::new(segment * 4 * PAGE, RECORD as usize).unwrap(),
                },
            },
        )
    }

    fn publish(index: &PageTable, cache_name: &str, etag: &str, segment: u64) -> PageId {
        let (page, entry) = page(cache_name, etag, segment);
        index.publish(page.clone(), entry).unwrap();
        page
    }

    /// Per-cache record bytes, and the aggregate payload, must equal a
    /// recomputation from live mappings.
    fn assert_accounting(index: &PageTable) {
        let mut expected = IndexMap::<CacheId, u64, FixedHash>::default();
        index.state.borrow().check();
        let pages = index.state.borrow().len() as u64;
        for view in index.state.borrow().iter() {
            *expected
                .entry(view.page.version.object.cache.clone())
                .or_default() += RECORD;
        }
        for (cache, bytes) in &expected {
            assert_eq!(resident(index, cache), *bytes, "{cache:?}");
        }
        let counted: u64 = index.cache_disk_bytes().iter().map(|(_, b)| b).sum();
        assert_eq!(counted, expected.values().sum::<u64>());
        assert_eq!(
            index.retention().snapshot().indexed_payload_bytes,
            pages * PAGE
        );
    }

    #[test]
    fn accounting_tracks_publish_replace_evict_remove_and_restore() {
        let env = racer_io::Env::host();
        let index = index(&env, 4, &["a", "b"]);
        let a0 = publish(&index, "a", "0", 0);
        publish(&index, "b", "0", 0);
        publish(&index, "b", "1", 0);
        assert_accounting(&index);
        assert_eq!(resident(&index, &cache("a")), RECORD);
        assert_eq!(resident(&index, &cache("b")), 2 * RECORD);
        // Replacement charges once.
        let (_, entry) = page("a", "0", 1);
        index.publish(a0, entry).unwrap();
        assert_accounting(&index);
        assert_eq!(resident(&index, &cache("a")), RECORD);
        publish(&index, "a", "1", 0);
        assert_accounting(&index);
        assert_eq!(index.state.borrow().len(), 4);
        // Segment removal releases charges too.
        index.remove_bounded(SegmentId(1), 8);
        assert_accounting(&index);
        let snapshot = index.snapshot().unwrap();
        let mut before = index.cache_disk_bytes();
        before.sort();
        // Restore rebuilds accounting from recovered mappings.
        index.restore(snapshot).unwrap();
        assert_accounting(&index);
        let mut after = index.cache_disk_bytes();
        after.sort();
        assert_eq!(after, before);
        index.remove_cache(&cache("b"));
        assert_accounting(&index);
        assert_eq!(resident(&index, &cache("b")), 0);
    }

    #[test]
    fn remove_caches_removes_only_listed_caches_in_one_call() {
        let env = racer_io::Env::host();
        let index = index(&env, 8, &["a", "b", "c"]);
        publish(&index, "a", "0", 0);
        publish(&index, "b", "0", 0);
        publish(&index, "c", "0", 0);
        index.remove_caches(&std::collections::HashSet::new());
        assert_eq!(index.state.borrow().len(), 3);
        index.remove_caches(&std::collections::HashSet::from([cache("a"), cache("c")]));
        assert_accounting(&index);
        assert_eq!(resident(&index, &cache("a")), 0);
        assert_eq!(resident(&index, &cache("c")), 0);
        assert_eq!(resident(&index, &cache("b")), RECORD);
        let s = index.state.borrow();
        assert_eq!(s.len(), 1);
        assert!(
            s.iter()
                .all(|view| view.page.version.object.cache == cache("b"))
        );
        assert!(s.metadata.keys().all(|v| v.object.cache == cache("b")));
    }
}

#[cfg(test)]
mod state_tests {
    use super::*;
    use crate::model::CacheKey;
    use crate::model::ObjectId;
    use crate::model::PageNumber;
    use crate::model::StrongEtag;
    use page_alloc::Extent;
    use page_alloc::Generation;
    use racer_wire::control::CacheId;

    fn page(cache: &str, etag: &str, number: u64) -> PageId {
        PageId {
            version: ObjectVersion {
                object: ObjectId {
                    cache: CacheId(cache.into()),
                    key: CacheKey([0; 32]),
                },
                etag: StrongEtag::test_value(etag),
            },
            number: PageNumber(number),
        }
    }

    fn entry(page: &PageId, segment: u64) -> IndexedPage {
        IndexedPage {
            page_size: racer_wire::object::PageSize::DEFAULT,
            location: RecordLocation {
                segment: SegmentId(segment),
                generation: Generation(1),
                extent: Extent::new(segment * 4096, 512).unwrap(),
            },
            metadata: VersionMetadata {
                content_type: None,
                version: page.version.clone(),
                length: 1 << 30,
            },
            key_id: KeyId([7; 16]),
        }
    }

    fn reservation_fixture() -> (State, Segments) {
        let segments = Segments::new(4096);
        segments
            .configure(
                4096 * 2,
                2,
                page_alloc::Alignment::new(512, 512, 512).unwrap(),
            )
            .unwrap();
        (State::new(1), segments)
    }

    fn written(page: &PageId, location: RecordLocation) -> IndexedPage {
        IndexedPage {
            location,
            ..entry(page, 0)
        }
    }

    #[test]
    fn publish_follows_reserve_append_write() {
        let (mut pages, segments) = reservation_fixture();
        let a = page("c", "a", 0);
        let mut reservation = pages.reserve(&a).unwrap();
        let (lease, location) = pages.append(&a, &mut reservation, &segments, 512).unwrap();
        assert!(!pages.can_evict(location.segment));
        drop(lease);
        assert_eq!(
            pages.publish(reservation, &a, written(&a, location)),
            Ok(true)
        );
        assert_eq!(pages.len(), 1);
        let arena = pages.arena.as_ref().unwrap();
        assert!(!arena.disk.references(PageSlot(1)));
        arena.disk.check_invariants();
        pages.check();
    }

    #[test]
    fn dropped_reservation_and_write_release_counts() {
        let (mut pages, segments) = reservation_fixture();
        let a = page("c", "a", 0);
        let reservation = pages.reserve(&a).unwrap();
        pages.release(reservation);
        assert!(!pages.arena.as_ref().unwrap().disk.references(PageSlot(0)));
        let mut reservation = pages.reserve(&a).unwrap();
        let (lease, location) = pages.append(&a, &mut reservation, &segments, 512).unwrap();
        pages.release(reservation);
        drop(lease);
        assert!(!pages.arena.as_ref().unwrap().disk.references(PageSlot(0)));
        assert!(pages.can_evict(location.segment));
        // Capacity 1 is free again.
        let b = page("c", "b", 0);
        let reservation = pages.reserve(&b).unwrap();
        pages.release(reservation);
        pages.arena.as_ref().unwrap().disk.check_invariants();
        pages.check();
    }

    #[test]
    fn reservation_of_a_replaced_arena_is_not_published() {
        let (mut pages, segments) = reservation_fixture();
        let a = page("c", "a", 0);
        let mut reservation = pages.reserve(&a).unwrap();
        let (lease, location) = pages.append(&a, &mut reservation, &segments, 512).unwrap();
        drop(lease);
        // A restore replaces the arena while the write is in flight.
        pages = State {
            epoch: pages.epoch + 1,
            ..State::new(1)
        };
        assert_eq!(
            pages.publish(reservation, &a, written(&a, location)),
            Ok(false)
        );
        assert!(pages.get(&a).is_none());
        // The new arena reserves and appends independently.
        let mut fresh = pages.reserve(&a).unwrap();
        let (_lease, location) = pages.append(&a, &mut fresh, &segments, 512).unwrap();
        assert_eq!(pages.publish(fresh, &a, written(&a, location)), Ok(true));
        pages.arena.as_ref().unwrap().disk.check_invariants();
        pages.check();
    }

    #[test]
    fn stored_pages_share_one_page_size_adopted_while_empty() {
        let small = racer_wire::object::PageSize::new(64 << 10).unwrap();
        let mut pages = State::new(4);
        let (a0, a1) = (page("c", "a", 0), page("c", "a", 1));
        let resized = |page: &PageId, segment| IndexedPage {
            page_size: small,
            ..entry(page, segment)
        };
        pages.insert(a0.clone(), resized(&a0, 0)).unwrap();
        assert_eq!(pages.page_size, small);
        assert_eq!(pages.get(&a0).unwrap().into_entry().page_size, small);
        // A record cut at another size never joins the table.
        assert_eq!(
            pages.insert(a1.clone(), entry(&a1, 1)),
            Err(Error::InvalidRequest)
        );
        assert!(pages.get(&a1).is_none());
        pages.insert(a1.clone(), resized(&a1, 1)).unwrap();
        assert!(pages.remove(&a0, None));
        assert!(pages.remove(&a1, None));
        // Empty again, the table adopts the next size.
        pages.insert(a0.clone(), entry(&a0, 2)).unwrap();
        assert_eq!(pages.page_size, racer_wire::object::PageSize::DEFAULT);
        pages.check();
    }

    #[test]
    fn versions_are_shared_and_released_with_their_last_page() {
        let mut pages = State::new(4);
        let (a0, a1) = (page("c", "a", 0), page("c", "a", 1));
        pages.insert(a0.clone(), entry(&a0, 0)).unwrap();
        pages.insert(a1.clone(), entry(&a1, 1)).unwrap();
        pages.insert(a1.clone(), entry(&a1, 2)).unwrap();
        assert_eq!(pages.versions[&a0.version].1, 2);
        assert_eq!(pages.location(&a1).unwrap().segment, SegmentId(2));
        pages.check();
        assert!(!pages.remove(&a0, Some(&entry(&a0, 5).location)));
        assert!(pages.remove(&a0, None));
        assert!(pages.version(&a0.version).is_some());
        assert!(pages.remove(&a1, None));
        assert!(pages.version(&a0.version).is_none());
        assert_eq!(pages.len(), 0);
        pages.check();
    }

    #[test]
    fn rekeying_keeps_pages_and_publish_order() {
        let mut pages = State::new(4);
        let ids: Vec<_> = (0..3).map(|n| page("c", "a", n)).collect();
        for (n, id) in ids.iter().enumerate() {
            pages.insert(id.clone(), entry(id, n as u64)).unwrap();
        }
        let key = KeyedState::new([7, 9]);
        pages.set_hash_key(key).unwrap();
        assert_eq!(pages.hash_key, key);
        assert_eq!(
            pages
                .walk(Walk::Ownership, 0, 8, |v| Some(v.page.clone()))
                .1,
            ids
        );
        pages.check();
    }

    #[test]
    fn full_arena_overloads_without_change() {
        let mut pages = State::new(1);
        let (a, b) = (page("c", "a", 0), page("c", "b", 0));
        pages.insert(a.clone(), entry(&a, 0)).unwrap();
        assert_eq!(
            pages.insert(b.clone(), entry(&b, 0)),
            Err(Error::Overloaded)
        );
        assert!(!pages.contains_key(&b));
        assert!(pages.version(&b.version).is_none());
        pages.check();
    }

    #[test]
    fn walks_resume_independently_and_restart_at_zero() {
        let mut pages = State::new(8);
        let ids: Vec<_> = (0..4).map(|n| page("c", "a", n)).collect();
        for (n, id) in ids.iter().enumerate() {
            pages.insert(id.clone(), entry(id, n as u64)).unwrap();
        }
        let numbers = |pages: &mut State, walk, token, limit| {
            let (token, out) = pages.walk(walk, token, limit, |view| Some(view.page.number.0));
            (token, out)
        };
        let (t, out) = numbers(&mut pages, Walk::Checkpoint, 0, 2);
        assert_eq!(out, [0, 1]);
        assert_ne!(t, 0);
        let (_, other) = numbers(&mut pages, Walk::KeySweep, 0, 3);
        assert_eq!(other, [0, 1, 2]);
        // Removing the parked page skips nothing; a replacement moves to the tail.
        pages.remove(&ids[1], None);
        pages.insert(ids[0].clone(), entry(&ids[0], 6)).unwrap();
        let (t2, out) = numbers(&mut pages, Walk::Checkpoint, t, 8);
        assert_eq!(out, [2, 3, 0]);
        assert_eq!(numbers(&mut pages, Walk::Checkpoint, t2, 8), (t2, vec![]));
        assert_eq!(numbers(&mut pages, Walk::Checkpoint, 0, 8).1, [2, 3, 0]);
    }

    #[test]
    fn cache_removal_and_resize_keep_order_and_counts() {
        let mut pages = State::new(4);
        let (a, b, c) = (page("x", "a", 0), page("y", "b", 0), page("x", "c", 0));
        for (n, id) in [&a, &b, &c].into_iter().enumerate() {
            pages.insert(id.clone(), entry(id, n as u64)).unwrap();
        }
        pages.resize(8).unwrap();
        assert_eq!(pages.slot_count, 8);
        assert_eq!(
            pages
                .walk(Walk::Ownership, 0, 8, |v| Some(v.page.clone()))
                .1,
            [a.clone(), b.clone(), c.clone()]
        );
        assert_eq!(pages.resize(2), Err(Error::InvalidConfiguration));
        pages.remove_caches([&CacheId("x".into())]);
        assert_eq!(pages.len(), 1);
        assert!(pages.contains_key(&b));
        assert!(pages.segment_empty(SegmentId(0)));
        assert_eq!(pages.segment(SegmentId(1), 4).len(), 1);
        pages.check();
        // A removed cache can return under a fresh index.
        pages.insert(a.clone(), entry(&a, 0)).unwrap();
        pages.check();
    }
}
