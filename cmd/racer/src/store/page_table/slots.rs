//! Slot arena of the page table: stored records, in-flight publications,
//! per-cache bytes, and segment heat over interned page slots.
//!
//! It performs no I/O. Pages are identified by [`PageSlot`] (a per-worker
//! arena index interned by the page table) and caches by [`CacheIdx`] (at
//! most [`MAX_CACHES`]) fenced by a generation in [`CacheKey`].
//!
//! # Invariants enforced by types
//!
//! - The arena stores only locations produced by [`Slots::append`] or a
//!   validated [`Slots::restore`] or [`Slots::place`].
//! - Publishing requires a [`SlotTicket`] from [`Slots::reserve`] and the
//!   [`Written`] token from [`Slots::write_complete`]; neither can be
//!   constructed or cloned outside this module.
//! - Segment generations come only from [`Segments`], which increments them
//!   monotonically on recycle.
//!
//! # Costs
//!
//! Per-segment eviction questions are O(1): `writes` (appends not yet
//! completed) is a counter kept incrementally. Eviction is one segment clock
//! ([`Slots::reclaim`]) that ages read heat as it visits. Removing a cache
//! or a segment walks only that cache's or segment's intrusive list. An entry
//! is at most 56 bytes: 48 for the record, segment and cache lists, plus 8 for
//! the publish-order (age) list that [`AgeCursor`] walks.

use page_alloc::{
    Error, Extent, Generation, Result, SegmentId, SegmentLease, SegmentState, Segments,
};
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

/// Maximum caches a disk index tracks at once: the bound on live [`CacheIdx`] values.
pub const MAX_CACHES: usize = 4096;

const NIL: u32 = u32::MAX;
const STORED: u8 = 1;
const INFLIGHT: u8 = 2;

/// Per-worker interned page identity.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct PageSlot(pub u32);

/// Node-assigned cache index, below [`MAX_CACHES`].
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct CacheIdx(pub u16);

/// A cache index fenced by the generation it was added under.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct CacheKey {
    idx: CacheIdx,

    generation: u32,
}

impl CacheKey {
    /// The cache index.
    pub fn idx(self) -> CacheIdx {
        self.idx
    }
}

/// Where a record lives: its segment, the segment generation it was
/// written in, and its byte range.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RecordLocation {
    /// Segment holding the record.
    pub segment: SegmentId,

    /// Segment generation the record was written in.
    pub generation: Generation,

    /// Byte range of the record.
    pub extent: Extent,
}

impl RecordLocation {
    /// Segment holding the record.
    pub fn segment(&self) -> SegmentId {
        self.segment
    }

    /// Segment generation the record was written in.
    pub fn generation(&self) -> Generation {
        self.generation
    }

    /// Byte range of the record.
    pub fn extent(&self) -> Extent {
        self.extent
    }
}

/// A stored entry as seen by callers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EntryView {
    /// Owning cache.
    pub cache: CacheIdx,

    /// Record location.
    pub location: RecordLocation,
}

/// An entry removed from the index.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Removed {
    /// Owning cache.
    pub cache: CacheIdx,

    /// Location the record occupied.
    pub location: RecordLocation,
}

/// Exclusive right to publish one slot. Not `Clone`; return it with
/// [`Slots::cancel`] if the write is abandoned.
#[must_use = "cancel or publish the ticket"]
#[derive(Debug)]
pub struct SlotTicket {
    slot: PageSlot,

    cache: CacheKey,
}

/// An append whose write is in flight. Keeps its segment from eviction.
#[must_use = "complete or fail the write"]
#[derive(Debug)]
pub struct Writing {
    ticket: SlotTicket,

    location: RecordLocation,
}

impl Writing {
    /// Where the record is being written.
    pub fn location(&self) -> RecordLocation {
        self.location
    }
}

/// Proof that a record's write completed.
#[must_use = "publish the written record"]
#[derive(Debug)]
pub struct Written {
    ticket: SlotTicket,

    location: RecordLocation,
}

/// Number of independent [`AgeCursor`]s per index.
pub const AGE_CURSORS: usize = 4;

/// One of [`AGE_CURSORS`] resumable walks over stored entries in publish
/// order (oldest first). The index repairs a cursor when the entry it last
/// returned is removed, so a walk never skips an entry that was stored when
/// the walk passed its position; a replaced entry moves to the tail and is
/// visited again.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AgeCursor(pub u8);

/// Bounds for one [`Slots::reclaim`] call.
#[derive(Clone, Copy, Debug)]
pub struct ReclaimBudget {
    /// Free segments to restore.
    pub free_reserve: usize,

    /// Segments the clock may visit (also capped at 64).
    pub max_visits: usize,

    /// Entries that may be removed.
    pub max_entries: usize,
}

/// One slot's record. Kept at 56 bytes; see the size test.
#[derive(Clone, Copy, Debug)]
struct Entry {
    generation: u64,

    offset: u64,

    length: u32,

    segment: u32,

    seg_prev: u32,

    seg_next: u32,

    cache_prev: u32,

    cache_next: u32,

    age_prev: u32,

    age_next: u32,

    cache: u16,

    flags: u8,
}

impl Entry {
    const EMPTY: Self = Self {
        generation: 0,
        offset: 0,
        length: 0,
        segment: NIL,
        seg_prev: NIL,
        seg_next: NIL,
        cache_prev: NIL,
        cache_next: NIL,
        age_prev: NIL,
        age_next: NIL,
        cache: 0,
        flags: 0,
    };

    fn stored(&self) -> bool {
        self.flags & STORED != 0
    }

    fn inflight(&self) -> bool {
        self.flags & INFLIGHT != 0
    }

    fn location(&self) -> RecordLocation {
        RecordLocation {
            segment: SegmentId(u64::from(self.segment)),
            generation: Generation(self.generation),
            extent: Extent::new(self.offset, self.length as usize).expect("validated extent"),
        }
    }

    /// Whether the slot counts toward occupied capacity.
    fn occupied(&self) -> bool {
        self.flags != 0
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct SegmentMeta {
    head: u32,

    entries: u32,

    bytes: u64,

    writes: u32,

    pins: usize,

    heat: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CacheState {
    Absent,
    Live,
    Draining,
}

#[derive(Clone, Copy, Debug)]
struct CacheMeta {
    generation: u32,

    state: CacheState,

    head: u32,

    entries: u32,

    bytes: u64,

    inflight: u32,
}

impl CacheMeta {
    const ABSENT: Self = Self {
        generation: 0,
        state: CacheState::Absent,
        head: NIL,
        entries: 0,
        bytes: 0,
        inflight: 0,
    };
}

#[derive(Clone, Copy)]
enum List {
    Segment,
    Cache,
}

/// Worker-wide budget for both ownership indexes. Allow four full overlapping
/// prefills, or more owners when they cover only part of the worker.
pub(super) fn pin_capacity(pages: usize) -> usize {
    pages.saturating_mul(4)
}

#[derive(Debug, Default)]
struct PrefillPins {
    // Last routing publication to acknowledge each slot on this owner.
    // Release nodes on partial sweeps instead of keeping each UID's peak capacity.
    slots: BTreeMap<u32, u64>,
    // Skip full scans between handoffs. A late arrival can lower this bound.
    floor: u64,
}

/// See the module docs.
#[derive(Debug)]
pub struct Slots {
    // Sweep by prefill, but checkpoint and unlink only the owners of a slot.
    // Both indexes share the UID and record its latest sequence per slot.
    pins: BTreeMap<Rc<str>, PrefillPins>,
    handoff_cursor: Option<(Rc<str>, u32)>,
    owners: HashMap<u32, BTreeMap<Rc<str>, u64>>,
    pin_count: usize,
    entries: Vec<Entry>,

    capacity: usize,

    occupied: usize,

    segments: Vec<SegmentMeta>,

    caches: Vec<CacheMeta>,

    hand: usize,

    age_head: u32,

    age_tail: u32,

    /// Last entry returned per cursor; `NIL` restarts at the oldest entry.
    cursors: [u32; AGE_CURSORS],
}

impl Slots {
    /// An empty index over `slots` page slots holding at most `capacity`
    /// stored or in-flight entries, across `segments` segments.
    pub fn new(slots: u32, capacity: usize, segments: usize) -> Result<Self> {
        if slots == NIL || segments >= NIL as usize {
            return Err(Error::InvalidConfiguration);
        }
        Ok(Self {
            pins: Default::default(),
            handoff_cursor: None,
            owners: Default::default(),
            pin_count: 0,
            entries: vec![Entry::EMPTY; slots as usize],
            capacity,
            occupied: 0,
            segments: vec![
                SegmentMeta {
                    head: NIL,
                    ..SegmentMeta::default()
                };
                segments
            ],
            caches: Vec::new(),
            hand: 0,
            age_head: NIL,
            age_tail: NIL,
            cursors: [NIL; AGE_CURSORS],
        })
    }

    /// Stored plus in-flight entries.
    pub fn len(&self) -> usize {
        self.occupied
    }

    /// Whether nothing is stored or in flight.
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.occupied == 0
    }

    fn entry(&self, slot: PageSlot) -> Result<&Entry> {
        self.entries
            .get(slot.0 as usize)
            .ok_or(Error::InvalidConfiguration)
    }

    /// Apply `change` to a slot and keep the capacity counter exact.
    fn update<T>(&mut self, slot: PageSlot, change: impl FnOnce(&mut Self) -> T) -> T {
        let before = self.entries[slot.0 as usize].occupied();
        let result = change(self);
        let after = self.entries[slot.0 as usize].occupied();
        match (before, after) {
            (false, true) => self.occupied += 1,
            (true, false) => self.occupied -= 1,
            _ => {}
        }
        result
    }

    fn links(&mut self, slot: u32, list: List) -> (&mut u32, &mut u32) {
        let entry = &mut self.entries[slot as usize];
        match list {
            List::Segment => (&mut entry.seg_prev, &mut entry.seg_next),
            List::Cache => (&mut entry.cache_prev, &mut entry.cache_next),
        }
    }

    fn head(&mut self, slot: u32, list: List) -> &mut u32 {
        let entry = self.entries[slot as usize];
        match list {
            List::Segment => &mut self.segments[entry.segment as usize].head,
            List::Cache => &mut self.caches[usize::from(entry.cache)].head,
        }
    }

    fn link(&mut self, slot: u32, list: List) {
        let head = *self.head(slot, list);
        let (prev, next) = self.links(slot, list);
        *prev = NIL;
        *next = head;
        if head != NIL {
            *self.links(head, list).0 = slot;
        }
        *self.head(slot, list) = slot;
    }

    fn unlink(&mut self, slot: u32, list: List) {
        let (prev, next) = {
            let (prev, next) = self.links(slot, list);
            (*prev, *next)
        };
        if prev == NIL {
            *self.head(slot, list) = next;
        } else {
            *self.links(prev, list).1 = next;
        }
        if next != NIL {
            *self.links(next, list).0 = prev;
        }
    }

    fn store(&mut self, slot: PageSlot, cache: CacheIdx, location: RecordLocation) {
        self.update(slot, |this| {
            let entry = &mut this.entries[slot.0 as usize];
            debug_assert!(!entry.stored());
            entry.generation = location.generation.0;
            entry.offset = location.extent.offset();
            entry.length = location.extent.length() as u32;
            entry.segment = location.segment.0 as u32;
            entry.cache = cache.0;
            entry.flags |= STORED;
            let length = u64::from(entry.length);
            let segment = &mut this.segments[location.segment.0 as usize];
            segment.entries += 1;
            segment.bytes += length;
            let meta = &mut this.caches[usize::from(cache.0)];
            meta.entries += 1;
            meta.bytes += length;
            this.link(slot.0, List::Segment);
            this.link(slot.0, List::Cache);
            this.age_push(slot.0);
        });
    }

    pub fn pin_count(&self) -> usize {
        self.pin_count
    }

    /// Preflight a single hold or a whole restored batch before inserting anything.
    pub fn can_pin<'a>(
        &self,
        slot: PageSlot,
        uids: impl ExactSizeIterator<Item = &'a str>,
    ) -> bool {
        let free = pin_capacity(self.capacity) - self.pin_count;
        if uids.len() <= free {
            return true;
        }
        self.owners
            .get(&slot.0)
            .is_some_and(|owners| uids.filter(|uid| !owners.contains_key(*uid)).count() <= free)
    }

    /// Preflight the whole checkpoint without probing every UID for each page.
    pub fn pin_counts(&self) -> impl Iterator<Item = (&str, usize)> {
        self.pins
            .iter()
            .map(|(uid, pins)| (uid.as_ref(), pins.slots.len()))
    }

    /// Checkpoint owners in UID order, independent of slot allocation order.
    pub fn pins(&self, slot: PageSlot) -> impl Iterator<Item = (&str, u64)> {
        self.owners
            .get(&slot.0)
            .into_iter()
            .flatten()
            .map(|(uid, &seq)| (uid.as_ref(), seq))
    }

    /// Return whether the checkpointed ownership changed. Renewals need no credit.
    pub fn pin(&mut self, slot: PageSlot, uid: &str, sequence: u64) -> Result<bool> {
        if !self.can_pin(slot, std::iter::once(uid)) {
            return Err(Error::Busy);
        }
        let entry = self.pins.entry(Rc::from(uid));
        let owner = Rc::clone(entry.key());
        let pins = entry.or_default();
        if let Some(previous) = pins.slots.get_mut(&slot.0) {
            if *previous >= sequence {
                return Ok(false);
            }
            *previous = sequence;
        } else {
            self.pin_count += 1;
            pins.floor = pins.floor.min(sequence);
            pins.slots.insert(slot.0, sequence);
            self.segments[self.entries[slot.0 as usize].segment as usize].pins += 1;
        }
        self.owners
            .entry(slot.0)
            .or_default()
            .insert(owner, sequence);
        Ok(true)
    }

    /// Resume by key so removals and failed probes cannot starve later holds.
    pub(super) fn stale_pins(&mut self, sequence: u64) -> Vec<(Rc<str>, PageSlot)> {
        let mut batch = Vec::new();
        let (start, slot) = self.handoff_cursor.take().unwrap_or_default();
        let mut scanned = 0;
        for (uid, pins) in self.pins.range(start.clone()..) {
            let first = if *uid == start { slot } else { 0 };
            for (&slot, &held) in pins.slots.range(first..) {
                if scanned == 1024 || batch.len() == 8 {
                    self.handoff_cursor = Some((uid.clone(), slot));
                    return batch;
                }
                scanned += 1;
                if held < sequence {
                    batch.push((uid.clone(), PageSlot(slot)));
                }
            }
        }
        batch
    }

    pub(super) fn release_stale_pin(&mut self, slot: PageSlot, uid: &str, sequence: u64) -> bool {
        let Some(pins) = self.pins.get_mut(uid) else {
            return false;
        };
        if pins.slots.get(&slot.0).is_none_or(|&held| held >= sequence) {
            return false;
        }
        pins.slots.remove(&slot.0);
        if pins.slots.is_empty() {
            self.pins.remove(uid);
        }
        self.unlink_pin(slot.0, uid);
        true
    }

    fn unlink_pin(&mut self, slot: u32, uid: &str) {
        let owners = self.owners.get_mut(&slot).expect("pinned slot");
        owners.remove(uid);
        if owners.is_empty() {
            self.owners.remove(&slot);
        }
        self.segments[self.entries[slot as usize].segment as usize].pins -= 1;
        self.pin_count -= 1;
    }

    pub fn retain_pins(&mut self, mut floor: impl FnMut(&str) -> Option<u64>) -> bool {
        let mut changed = false;
        let mut prefills = std::mem::take(&mut self.pins);
        prefills.retain(|uid, pins| {
            let minimum = floor(uid);
            if minimum.is_some_and(|seq| seq <= pins.floor) {
                return !pins.slots.is_empty();
            }
            pins.slots.retain(|&slot, sequence| {
                if minimum.is_some_and(|seq| *sequence >= seq) {
                    return true;
                }
                self.unlink_pin(slot, uid);
                changed = true;
                false
            });
            pins.floor = minimum.unwrap_or_default();
            !pins.slots.is_empty()
        });
        self.pins = prefills;
        changed
    }

    fn replace(&mut self, slot: PageSlot, next: SegmentId) -> Option<Removed> {
        if !self.entries[slot.0 as usize].stored() {
            return None;
        }
        Some(self.unlink_record(slot, Some(next)))
    }

    fn unstore(&mut self, slot: PageSlot) -> Removed {
        self.unlink_record(slot, None)
    }

    fn unlink_record(&mut self, slot: PageSlot, next: Option<SegmentId>) -> Removed {
        self.update(slot, |this| {
            this.unlink(slot.0, List::Segment);
            this.unlink(slot.0, List::Cache);
            this.age_unlink(slot.0);
            let entry = &mut this.entries[slot.0 as usize];
            debug_assert!(entry.stored());
            let removed = Removed {
                cache: CacheIdx(entry.cache),
                location: entry.location(),
            };
            entry.flags &= !STORED;
            let length = u64::from(entry.length);
            if this.segments[entry.segment as usize].pins != 0
                && let Some(owners) = this.owners.get(&slot.0)
            {
                this.segments[entry.segment as usize].pins -= owners.len();
                if let Some(id) = next {
                    this.segments[id.0 as usize].pins += owners.len();
                } else {
                    this.pin_count -= owners.len();
                    for uid in owners.keys() {
                        let pins = this.pins.get_mut(uid).expect("pinned prefill");
                        pins.slots.remove(&slot.0);
                        if pins.slots.is_empty() {
                            this.pins.remove(uid);
                        }
                    }
                    this.owners.remove(&slot.0);
                }
            }
            let segment = &mut this.segments[entry.segment as usize];
            segment.entries -= 1;
            segment.bytes -= length;
            let meta = &mut this.caches[usize::from(entry.cache)];
            meta.entries -= 1;
            meta.bytes -= length;
            entry.segment = NIL;
            this.settle_cache(removed.cache);
            removed
        })
    }

    fn age_push(&mut self, slot: u32) {
        let tail = self.age_tail;
        let entry = &mut self.entries[slot as usize];
        entry.age_prev = tail;
        entry.age_next = NIL;
        if tail == NIL {
            self.age_head = slot;
        } else {
            self.entries[tail as usize].age_next = slot;
        }
        self.age_tail = slot;
    }

    fn age_unlink(&mut self, slot: u32) {
        let Entry {
            age_prev: prev,
            age_next: next,
            ..
        } = self.entries[slot as usize];
        if prev == NIL {
            self.age_head = next;
        } else {
            self.entries[prev as usize].age_next = next;
        }
        if next == NIL {
            self.age_tail = prev;
        } else {
            self.entries[next as usize].age_prev = prev;
        }
        // A cursor parked on this entry resumes at its successor.
        for cursor in &mut self.cursors {
            if *cursor == slot {
                *cursor = prev;
            }
        }
    }

    // ---- publish order ----

    /// Restart `cursor` at the oldest stored entry.
    pub fn age_reset(&mut self, cursor: AgeCursor) {
        if let Some(position) = self.cursors.get_mut(usize::from(cursor.0)) {
            *position = NIL;
        }
    }

    /// Stored entries after `cursor`'s position, oldest first, skipping
    /// caches being removed. Does not move the cursor; callers bound the walk
    /// with [`Iterator::take`] and then call [`Self::age_seek`].
    pub fn age_entries(
        &self,
        cursor: AgeCursor,
    ) -> impl Iterator<Item = (PageSlot, EntryView)> + '_ {
        let mut next = match self.cursors.get(usize::from(cursor.0)) {
            Some(&NIL) | None => self.age_head,
            Some(&slot) => self.entries[slot as usize].age_next,
        };
        std::iter::from_fn(move || {
            while next != NIL {
                let slot = PageSlot(next);
                next = self.entries[next as usize].age_next;
                if let Some(view) = self.get(slot) {
                    return Some((slot, view));
                }
            }
            None
        })
    }

    /// Park `cursor` on stored `slot`, normally the last entry a walk
    /// returned.
    pub fn age_seek(&mut self, cursor: AgeCursor, slot: PageSlot) -> Result<()> {
        if !self.entry(slot)?.stored() {
            return Err(Error::Stale);
        }
        let position = self
            .cursors
            .get_mut(usize::from(cursor.0))
            .ok_or(Error::InvalidConfiguration)?;
        *position = slot.0;
        Ok(())
    }

    // ---- caches ----

    /// Start accepting publications for `idx`. Fails with `Busy` while a
    /// previous cache at this index is still draining.
    pub fn add_cache(&mut self, idx: CacheIdx) -> Result<CacheKey> {
        let index = usize::from(idx.0);
        if index >= MAX_CACHES {
            return Err(Error::InvalidConfiguration);
        }
        if self.caches.len() <= index {
            self.caches.resize(index + 1, CacheMeta::ABSENT);
        }
        let meta = &mut self.caches[index];
        if meta.state != CacheState::Absent {
            return Err(Error::Busy);
        }
        meta.state = CacheState::Live;
        Ok(CacheKey {
            idx,
            generation: meta.generation,
        })
    }

    fn live(&self, key: CacheKey) -> bool {
        self.caches
            .get(usize::from(key.idx.0))
            .is_some_and(|meta| meta.state == CacheState::Live && meta.generation == key.generation)
    }

    fn settle_cache(&mut self, idx: CacheIdx) {
        let meta = &mut self.caches[usize::from(idx.0)];
        if meta.state == CacheState::Draining && meta.entries == 0 && meta.inflight == 0 {
            meta.state = CacheState::Absent;
            meta.generation = meta.generation.wrapping_add(1);
        }
    }

    /// Stop serving `key` and remove up to `budget` of its entries. Returns
    /// `true` once the cache is gone and its index can be reused; in-flight
    /// publications must be published (rejected) or canceled first.
    pub fn remove_cache(
        &mut self,
        key: CacheKey,
        budget: usize,
        mut removed: impl FnMut(PageSlot, Removed),
    ) -> Result<bool> {
        let index = usize::from(key.idx.0);
        let meta = self.caches.get_mut(index).ok_or(Error::Stale)?;
        if meta.generation != key.generation || meta.state == CacheState::Absent {
            return Err(Error::Stale);
        }
        meta.state = CacheState::Draining;
        for _ in 0..budget {
            let head = self.caches[index].head;
            if head == NIL {
                break;
            }
            let entry = self.unstore(PageSlot(head));
            removed(PageSlot(head), entry);
        }
        self.settle_cache(key.idx);
        Ok(self.caches[index].state == CacheState::Absent)
    }

    /// Bytes stored for a live or draining cache.
    pub fn cache_bytes(&self, idx: CacheIdx) -> u64 {
        self.caches
            .get(usize::from(idx.0))
            .map_or(0, |meta| meta.bytes)
    }

    // ---- lookup ----

    /// The stored entry for `slot`, unless its cache is being removed.
    pub fn get(&self, slot: PageSlot) -> Option<EntryView> {
        let entry = self.entry(slot).ok()?;
        if !entry.stored() || self.caches[usize::from(entry.cache)].state != CacheState::Live {
            return None;
        }
        Some(EntryView {
            cache: CacheIdx(entry.cache),
            location: entry.location(),
        })
    }

    /// Whether a publication for `slot` is in flight.
    #[cfg(test)]
    pub fn is_inflight(&self, slot: PageSlot) -> bool {
        self.entry(slot).is_ok_and(Entry::inflight)
    }

    /// Whether `slot` is stored (even in a draining cache) or in flight, so
    /// its interned identity must be kept.
    pub fn references(&self, slot: PageSlot) -> bool {
        self.entry(slot)
            .is_ok_and(|entry| entry.stored() || entry.inflight())
    }

    /// Every stored entry, in slot order (for checkpoints).
    pub fn iter(&self) -> impl Iterator<Item = (PageSlot, EntryView)> + '_ {
        (0..self.entries.len() as u32)
            .filter_map(|slot| Some((PageSlot(slot), self.get(PageSlot(slot))?)))
    }

    /// Record a read hit, raising its segment's retention score.
    pub fn touch(&mut self, slot: PageSlot) {
        if let Ok(&entry) = self.entry(slot)
            && entry.stored()
        {
            let segment = &mut self.segments[entry.segment as usize];
            segment.heat = segment.heat.saturating_add(1);
        }
    }

    // ---- publication ----

    fn check_reserve(&self, slot: PageSlot, cache: CacheKey, freed: usize) -> Result<()> {
        let entry = self.entry(slot)?;
        if !self.live(cache) {
            return Err(Error::Stale);
        }
        if entry.inflight() {
            return Err(Error::Busy);
        }
        if !entry.stored() && self.occupied - freed >= self.capacity {
            return Err(Error::Busy);
        }
        Ok(())
    }

    fn reserve_unchecked(&mut self, slot: PageSlot, cache: CacheKey) -> SlotTicket {
        self.update(slot, |this| this.entries[slot.0 as usize].flags |= INFLIGHT);
        self.caches[usize::from(cache.idx.0)].inflight += 1;
        SlotTicket { slot, cache }
    }

    /// Reserve the right to publish `slot` for `cache`. A stored slot may be
    /// re-published (replacing its record) without extra capacity.
    pub fn reserve(&mut self, slot: PageSlot, cache: CacheKey) -> Result<SlotTicket> {
        self.check_reserve(slot, cache, 0)?;
        Ok(self.reserve_unchecked(slot, cache))
    }

    fn release_ticket(&mut self, ticket: SlotTicket) {
        let SlotTicket { slot, cache } = ticket;
        self.update(slot, |this| {
            this.entries[slot.0 as usize].flags &= !INFLIGHT
        });
        self.caches[usize::from(cache.idx.0)].inflight -= 1;
        self.settle_cache(cache.idx);
    }

    /// Abandon a reservation.
    pub fn cancel(&mut self, ticket: SlotTicket) {
        self.release_ticket(ticket);
    }

    /// Reserve disk space for `ticket`'s record. The returned lease must stay
    /// alive until the write completes; the segment is not evicted meanwhile.
    pub fn append(
        &mut self,
        segments: &Segments,
        ticket: SlotTicket,
        length: usize,
    ) -> std::result::Result<(SegmentLease, Writing), (SlotTicket, Error)> {
        // Check before appending: a lease dropped on this error path would
        // strand its extent until the segment is recycled.
        if segments.count() > self.segments.len() {
            return Err((ticket, Error::InvalidConfiguration));
        }
        let (lease, extent) = match segments.append(length) {
            Ok(appended) => appended,
            Err(error) => return Err((ticket, error)),
        };
        self.segments[lease.id().0 as usize].writes += 1;
        let location = RecordLocation {
            segment: lease.id(),
            generation: lease.generation(),
            extent,
        };
        Ok((lease, Writing { ticket, location }))
    }

    fn end_write(&mut self, location: RecordLocation) {
        self.segments[location.segment.0 as usize].writes -= 1;
    }

    /// The write landed; publication may proceed.
    pub fn write_complete(&mut self, writing: Writing) -> Written {
        self.end_write(writing.location);
        Written {
            ticket: writing.ticket,
            location: writing.location,
        }
    }

    /// The write failed; the reservation is released.
    pub fn write_failed(&mut self, writing: Writing) {
        self.end_write(writing.location);
        self.release_ticket(writing.ticket);
    }

    /// Make a written record visible, replacing any previous record of the
    /// slot. A cache removed since reservation rejects with `Stale`.
    pub fn publish(&mut self, written: Written) -> Result<Option<Removed>> {
        let Written { ticket, location } = written;
        let slot = ticket.slot;
        let cache = ticket.cache;
        let live = self.live(cache);
        self.release_ticket(ticket);
        if !live {
            return Err(Error::Stale);
        }
        let previous = self.replace(slot, location.segment);
        self.store(slot, cache.idx, location);
        Ok(previous)
    }

    /// Remove `slot`'s stored record.
    pub fn remove(&mut self, slot: PageSlot) -> Option<Removed> {
        self.entry(slot).ok()?.stored().then(|| self.unstore(slot))
    }

    /// Remove `slot` only if it still points at `location`.
    pub fn remove_if(&mut self, slot: PageSlot, location: &RecordLocation) -> Option<Removed> {
        let entry = self.entry(slot).ok()?;
        (entry.stored() && entry.location() == *location).then(|| self.unstore(slot))
    }

    /// Segments in the table.
    #[cfg(test)]
    pub fn segment_count(&self) -> usize {
        self.segments.len()
    }

    /// Grow the segment table to at least `count` segments.
    pub fn ensure_segments(&mut self, count: usize) -> Result<()> {
        if count >= NIL as usize {
            return Err(Error::InvalidConfiguration);
        }
        if self.segments.len() < count {
            self.segments.resize(
                count,
                SegmentMeta {
                    head: NIL,
                    ..SegmentMeta::default()
                },
            );
        }
        Ok(())
    }

    /// Store a record at a location the caller has already validated (a
    /// completed catalog write or a checked checkpoint entry), replacing any
    /// record of `slot`. The segment table grows to cover `segment`. Unlike
    /// [`Self::restore`], `capacity` is not checked: the caller admits pages.
    pub fn place(
        &mut self,
        slot: PageSlot,
        cache: CacheKey,
        segment: SegmentId,
        generation: Generation,
        extent: Extent,
    ) -> Result<Option<Removed>> {
        self.entry(slot)?;
        if !self.live(cache) {
            return Err(Error::Stale);
        }
        let index = usize::try_from(segment.0).map_err(|_| Error::Corrupt)?;
        if u32::try_from(extent.length()).is_err() {
            return Err(Error::Corrupt);
        }
        self.ensure_segments(index.checked_add(1).ok_or(Error::Corrupt)?)
            .map_err(|_| Error::Corrupt)?;
        let previous = self.replace(slot, segment);
        self.store(
            slot,
            cache.idx,
            RecordLocation {
                segment,
                generation,
                extent,
            },
        );
        Ok(previous)
    }

    // ---- segments and eviction ----

    /// Whether no in-flight write targets `segment`.
    pub fn can_reclaim(&self, segment: SegmentId) -> bool {
        self.segments
            .get(segment.0 as usize)
            .is_some_and(|meta| meta.writes == 0)
    }

    /// Whether `segment` may be evicted: no write or prefill holds it.
    pub fn can_evict(&self, segment: SegmentId) -> bool {
        self.can_reclaim(segment) && self.segments[segment.0 as usize].pins == 0
    }

    /// Stored entries in `segment`, most recently stored first. Callers bound
    /// the walk with [`Iterator::take`].
    pub fn segment_entries(
        &self,
        segment: SegmentId,
    ) -> impl Iterator<Item = (PageSlot, EntryView)> + '_ {
        let mut cursor = self
            .segments
            .get(segment.0 as usize)
            .map_or(NIL, |meta| meta.head);
        std::iter::from_fn(move || {
            if cursor == NIL {
                return None;
            }
            let slot = PageSlot(cursor);
            let entry = &self.entries[cursor as usize];
            cursor = entry.seg_next;
            Some((
                slot,
                EntryView {
                    cache: CacheIdx(entry.cache),
                    location: entry.location(),
                },
            ))
        })
    }

    /// Stored records and bytes in `segment`.
    pub fn segment_usage(&self, segment: SegmentId) -> (u32, u64) {
        self.segments
            .get(segment.0 as usize)
            .map_or((0, 0), |meta| (meta.entries, meta.bytes))
    }

    /// Run the segment clock until `free_reserve` segments are free or the
    /// budget is spent. Evicting segments finish first, then sealed ones
    /// with the lowest read heat; visiting a segment halves its heat. Removed
    /// entries are reported to `removed`. Returns `Busy` if the reserve is not
    /// met yet (for example, leases still draining).
    pub fn reclaim(
        &mut self,
        segments: &Segments,
        budget: ReclaimBudget,
        mut removed: impl FnMut(PageSlot, Removed),
    ) -> Result<()> {
        if budget.free_reserve == 0 {
            return Ok(());
        }
        let count = segments.count().min(self.segments.len());
        if count == 0 {
            return Err(Error::Unavailable);
        }
        let target = budget.free_reserve.min(count);
        if segments.free_count() >= target && segments.evicting_count() == 0 {
            return Ok(());
        }
        let mut candidates = Vec::new();
        for visit in 0..count.min(budget.max_visits).min(64) {
            let index = self.hand % count;
            self.hand = (index + 1) % count;
            let id = SegmentId(index as u64);
            let state = segments.state(id)?;
            let heat = self.segments[index].heat;
            self.segments[index].heat /= 2;
            let evicting = state == SegmentState::Evicting;
            if !(evicting || state == SegmentState::Sealed) || !self.can_reclaim(id) {
                continue;
            }
            if !evicting && !self.can_evict(id) {
                continue;
            }
            let value = if evicting { 0 } else { heat };
            candidates.push((!evicting, value, visit, id));
        }
        candidates.sort_unstable_by_key(|(sealed, heat, visit, _)| (*sealed, *heat, *visit));
        let mut entries_left = budget.max_entries;
        for (sealed, _, _, id) in candidates {
            if sealed
                && (segments.free_count() + segments.evicting_count() >= target
                    || !self.can_evict(id))
            {
                continue;
            }
            let index = id.0 as usize;
            if sealed && entries_left == 0 && self.segments[index].entries != 0 {
                continue;
            }
            segments.begin_evict(id)?;
            while entries_left != 0 {
                let head = self.segments[index].head;
                if head == NIL {
                    break;
                }
                let entry = self.unstore(PageSlot(head));
                removed(PageSlot(head), entry);
                entries_left -= 1;
            }
            if self.segments[index].entries == 0 {
                match segments.recycle(id) {
                    Ok(()) | Err(Error::Busy) => {}
                    Err(error) => return Err(error),
                }
                self.segments[index].heat = 0;
            }
        }
        if segments.free_count() >= target {
            Ok(())
        } else {
            Err(Error::Busy)
        }
    }

    /// Recompute every counter from scratch and compare (test support).
    #[cfg(test)]
    pub(crate) fn check_invariants(&self) {
        let mut occupied = 0;
        let mut segments = vec![(0u32, 0u64); self.segments.len()];
        let mut caches = vec![(0u32, 0u64); self.caches.len()];
        for entry in &self.entries {
            occupied += usize::from(entry.flags != 0);
            if entry.stored() {
                let s = &mut segments[entry.segment as usize];
                s.0 += 1;
                s.1 += u64::from(entry.length);
                let c = &mut caches[usize::from(entry.cache)];
                c.0 += 1;
                c.1 += u64::from(entry.length);
            }
        }
        assert_eq!(occupied, self.occupied);
        for (index, meta) in self.segments.iter().enumerate() {
            assert_eq!((meta.entries, meta.bytes), segments[index]);
            let mut walked = 0;
            let mut cursor = meta.head;
            while cursor != NIL {
                assert_eq!(self.entries[cursor as usize].segment as usize, index);
                walked += 1;
                cursor = self.entries[cursor as usize].seg_next;
            }
            assert_eq!(walked, meta.entries);
        }
        for (index, meta) in self.caches.iter().enumerate() {
            assert_eq!((meta.entries, meta.bytes), caches[index]);
            let mut walked = 0;
            let mut cursor = meta.head;
            while cursor != NIL {
                assert_eq!(usize::from(self.entries[cursor as usize].cache), index);
                walked += 1;
                cursor = self.entries[cursor as usize].cache_next;
            }
            assert_eq!(walked, meta.entries);
        }
        let stored = self.entries.iter().filter(|entry| entry.stored()).count();
        let (mut walked, mut prev, mut cursor) = (0, NIL, self.age_head);
        while cursor != NIL {
            let entry = &self.entries[cursor as usize];
            assert!(entry.stored());
            assert_eq!(entry.age_prev, prev);
            walked += 1;
            prev = cursor;
            cursor = entry.age_next;
        }
        assert_eq!((walked, prev), (stored, self.age_tail));
        for cursor in self.cursors {
            assert!(cursor == NIL || self.entries[cursor as usize].stored());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use page_alloc::Alignment;
    use std::collections::BTreeSet;

    const SEGMENT: u64 = 4096;

    fn segments(count: usize) -> Segments {
        let segments = Segments::new(SEGMENT);
        segments
            .configure(
                SEGMENT * count as u64,
                count,
                Alignment::new(512, 512, 512).unwrap(),
            )
            .unwrap();
        segments
    }

    fn write(
        index: &mut Slots,
        segments: &Segments,
        slot: u32,
        cache: CacheKey,
        length: usize,
    ) -> Result<Option<Removed>> {
        let ticket = index.reserve(PageSlot(slot), cache)?;
        let (lease, writing) =
            index
                .append(segments, ticket, length)
                .map_err(|(ticket, error)| {
                    index.cancel(ticket);
                    error
                })?;
        drop(lease);
        let written = index.write_complete(writing);
        index.publish(written)
    }

    fn walk(index: &mut Slots, cursor: AgeCursor, limit: usize) -> Vec<u32> {
        let slots: Vec<u32> = index
            .age_entries(cursor)
            .take(limit)
            .map(|(slot, _)| slot.0)
            .collect();
        if let Some(&last) = slots.last() {
            index.age_seek(cursor, PageSlot(last)).unwrap();
        }
        slots
    }

    #[test]
    fn checkpoint_pins_follow_each_slot_through_replacement_sweep_and_reuse() {
        let segments = segments(2);
        let mut index = Slots::new(3, 3, 2).unwrap();
        let cache = index.add_cache(CacheIdx(0)).unwrap();
        for slot in 0..3 {
            write(&mut index, &segments, slot, cache, 512).unwrap();
        }
        let (a, b, c) = (PageSlot(0), PageSlot(1), PageSlot(2));
        index.pin(a, "z", 1).unwrap();
        index.pin(b, "b", 2).unwrap();
        index.pin(a, "a", 1).unwrap();
        assert!(index.pin(a, "z", 3).unwrap());
        assert!(!index.pin(a, "z", 2).unwrap());
        assert_eq!(index.pins(a).collect::<Vec<_>>(), [("a", 1), ("z", 3)]);
        assert_eq!(index.pins(b).collect::<Vec<_>>(), [("b", 2)]);
        assert_eq!(index.pins(c).next(), None);

        let old = index.get(a).unwrap().location.segment;
        write(&mut index, &segments, a.0, cache, SEGMENT as usize).unwrap();
        let new = index.get(a).unwrap().location.segment;
        assert_ne!(old, new);
        assert!(index.retain_pins(|_| Some(3)));
        assert!(index.can_evict(old));
        assert!(!index.can_evict(new));
        assert_eq!(index.pins(a).collect::<Vec<_>>(), [("z", 3)]);
        assert_eq!(index.pins(b).next(), None);

        let location = index.remove(a).unwrap().location;
        assert!(index.can_evict(new));
        index
            .place(a, cache, new, location.generation, location.extent)
            .unwrap();
        assert_eq!(index.pins(a).next(), None);
        assert_eq!(index.pin_counts().next(), None);
    }

    #[test]
    fn prefill_handoff_rotates_past_failures_and_preserves_renewed_and_shared_holds() {
        let mut index = Slots::new(9, 9, 9).unwrap();
        let segments = segments(9);
        let cache = index.add_cache(CacheIdx(0)).unwrap();
        for slot in 0..9 {
            write(&mut index, &segments, slot, cache, SEGMENT as usize).unwrap();
            index.pin(PageSlot(slot), "a", 1).unwrap();
        }
        let last = PageSlot(8);
        index.pin(last, "b", 1).unwrap();
        assert_eq!(index.stale_pins(2).len(), 8);
        // None of the first batch acknowledged. The next sweep still reaches both UIDs.
        assert_eq!(
            index.stale_pins(2),
            [(Rc::from("a"), last), (Rc::from("b"), last)]
        );
        let segment = index.get(last).unwrap().location.segment;
        assert!(index.release_stale_pin(last, "a", 2));
        index.pin(last, "b", 2).unwrap();
        assert!(!index.release_stale_pin(last, "b", 2));
        assert!(!index.can_evict(segment));
        assert_eq!(index.pins(last).collect::<Vec<_>>(), [("b", 2)]);
        assert_eq!(index.stale_pins(2).len(), 8);
        index.check_invariants();
    }

    #[test]
    fn prefill_handoff_releases_only_moved_pages_after_each_uid_is_ready() {
        let mut index = Slots::new(3, 3, 3).unwrap();
        let cache = index.add_cache(CacheIdx(0)).unwrap();
        for slot in 0..3 {
            index
                .place(
                    PageSlot(slot),
                    cache,
                    SegmentId(u64::from(slot)),
                    Generation(1),
                    Extent::new(0, 512).unwrap(),
                )
                .unwrap();
            index.pin(PageSlot(slot), "a", 1).unwrap();
        }
        index.pin(PageSlot(1), "b", 1).unwrap();

        // Only page 2 still ranks here. A late request must not undo its renewal.
        index.pin(PageSlot(2), "a", 2).unwrap();
        index.pin(PageSlot(2), "a", 1).unwrap();
        index.retain_pins(|_| Some(0));
        assert!(!index.can_evict(SegmentId(0)));
        index.retain_pins(|uid| Some(if uid == "a" { 2 } else { 0 }));
        assert!(index.can_evict(SegmentId(0)));
        assert!(!index.can_evict(SegmentId(1)));
        assert!(!index.can_evict(SegmentId(2)));

        // An old fill finishing after the sweep is obsolete on the next pass.
        index.pin(PageSlot(0), "a", 1).unwrap();
        index.retain_pins(|_| Some(2));
        assert!(index.can_evict(SegmentId(0)));
        assert!(index.can_evict(SegmentId(1)));
        assert!(!index.can_evict(SegmentId(2)));
        index.retain_pins(|_| None);
        assert!(index.can_evict(SegmentId(2)));
    }

    #[test]
    fn age_cursors_resume_across_removal_and_replacement_without_skips() {
        let segments = segments(8);
        let mut index = Slots::new(16, 16, 8).unwrap();
        let cache = index.add_cache(CacheIdx(0)).unwrap();
        for slot in [5, 1, 9, 3] {
            write(&mut index, &segments, slot, cache, 512).unwrap();
        }
        let (a, b) = (AgeCursor(0), AgeCursor(1));
        assert_eq!(walk(&mut index, a, 2), [5, 1]);
        assert_eq!(walk(&mut index, b, 1), [5]);
        // Removing the parked entry resumes at its successor.
        index.remove(PageSlot(1)).unwrap();
        // Replacing an entry moves it to the tail; it is visited again.
        write(&mut index, &segments, 5, cache, 512).unwrap();
        index.check_invariants();
        assert_eq!(walk(&mut index, a, 8), [9, 3, 5]);
        assert_eq!(walk(&mut index, b, 8), [9, 3, 5]);
        // New publications are visited by a finished walk.
        write(&mut index, &segments, 7, cache, 512).unwrap();
        assert_eq!(walk(&mut index, a, 8), [7]);
        // Removing the head and the parked tail restarts or resumes correctly.
        index.remove(PageSlot(7)).unwrap();
        index.remove(PageSlot(9)).unwrap();
        index.check_invariants();
        assert_eq!(walk(&mut index, a, 8), Vec::<u32>::new());
        index.age_reset(b);
        assert_eq!(walk(&mut index, b, 8), [3, 5]);
        assert_eq!(index.age_seek(a, PageSlot(9)), Err(Error::Stale));
        assert_eq!(
            index.age_seek(AgeCursor(AGE_CURSORS as u8), PageSlot(3)),
            Err(Error::InvalidConfiguration)
        );
    }

    #[test]
    fn place_grows_segments_replaces_and_rejects_stale_caches() {
        let mut index = Slots::new(4, 1, 1).unwrap();
        let cache = index.add_cache(CacheIdx(0)).unwrap();
        let extent = Extent::new(0, 512).unwrap();
        assert_eq!(
            index.place(PageSlot(0), cache, SegmentId(3), Generation(1), extent),
            Ok(None)
        );
        // Capacity belongs to the caller; a second slot still places.
        index
            .place(PageSlot(1), cache, SegmentId(0), Generation(1), extent)
            .unwrap();
        let removed = index
            .place(PageSlot(0), cache, SegmentId(2), Generation(4), extent)
            .unwrap()
            .unwrap();
        assert_eq!(removed.location.segment(), SegmentId(3));
        assert_eq!(index.segment_usage(SegmentId(3)), (0, 0));
        assert_eq!(index.segment_usage(SegmentId(2)), (1, 512));
        assert_eq!(index.len(), 2);
        index.check_invariants();
        assert!(index.remove_cache(cache, 8, |_, _| {}).unwrap());
        assert_eq!(
            index.place(PageSlot(0), cache, SegmentId(0), Generation(1), extent),
            Err(Error::Stale)
        );
        assert_eq!(
            index.place(PageSlot(9), cache, SegmentId(0), Generation(1), extent),
            Err(Error::InvalidConfiguration)
        );
    }

    #[test]
    fn entry_fits_target_size() {
        assert!(
            std::mem::size_of::<Entry>() <= 56,
            "{}",
            std::mem::size_of::<Entry>()
        );
    }

    #[test]
    fn rejects_bad_configuration() {
        assert!(Slots::new(u32::MAX, 1, 1).is_err());
        let mut index = Slots::new(1, 1, 1).unwrap();
        assert_eq!(
            index.add_cache(CacheIdx(4096)),
            Err(Error::InvalidConfiguration)
        );
        let cache = index.add_cache(CacheIdx(0)).unwrap();
        assert_eq!(index.add_cache(CacheIdx(0)), Err(Error::Busy));
        assert!(index.reserve(PageSlot(1), cache).is_err());
        assert!(index.get(PageSlot(9)).is_none());
    }

    #[test]
    fn publishes_replaces_and_removes() {
        let segments = segments(4);
        let mut index = Slots::new(8, 8, 4).unwrap();
        let a = index.add_cache(CacheIdx(1)).unwrap();
        let b = index.add_cache(CacheIdx(2)).unwrap();
        assert_eq!(write(&mut index, &segments, 0, a, 512), Ok(None));
        let first = index.get(PageSlot(0)).unwrap();
        assert_eq!(first.cache, CacheIdx(1));
        assert_eq!(first.location.extent().length(), 512);
        assert_eq!(index.cache_bytes(CacheIdx(1)), 512);
        let replaced = write(&mut index, &segments, 0, b, 1024).unwrap().unwrap();
        assert_eq!(replaced.location, first.location);
        assert_eq!(index.cache_bytes(CacheIdx(1)), 0);
        assert_eq!(index.cache_bytes(CacheIdx(2)), 1024);
        assert_eq!(index.len(), 1);
        let location = index.get(PageSlot(0)).unwrap().location;
        assert!(index.remove_if(PageSlot(0), &first.location).is_none());
        assert!(index.remove_if(PageSlot(0), &location).is_some());
        assert!(index.remove(PageSlot(0)).is_none());
        assert!(index.is_empty());
        index.check_invariants();
    }

    #[test]
    fn capacity_and_duplicate_reservations() {
        let segments = segments(4);
        let mut index = Slots::new(8, 2, 4).unwrap();
        let cache = index.add_cache(CacheIdx(0)).unwrap();
        write(&mut index, &segments, 0, cache, 512).unwrap();
        let ticket = index.reserve(PageSlot(1), cache).unwrap();
        assert_eq!(index.reserve(PageSlot(1), cache).unwrap_err(), Error::Busy);
        assert_eq!(index.reserve(PageSlot(2), cache).unwrap_err(), Error::Busy);
        // Re-publishing a stored slot needs no new capacity.
        let again = index.reserve(PageSlot(0), cache).unwrap();
        index.cancel(again);
        index.cancel(ticket);
        assert_eq!(index.len(), 1);
        index.check_invariants();
    }

    #[test]
    fn cache_generations_fence_reuse() {
        let segments = segments(4);
        let mut index = Slots::new(8, 8, 4).unwrap();
        let old = index.add_cache(CacheIdx(3)).unwrap();
        write(&mut index, &segments, 0, old, 512).unwrap();
        write(&mut index, &segments, 1, old, 512).unwrap();
        let ticket = index.reserve(PageSlot(2), old).unwrap();
        let (lease, writing) = index.append(&segments, ticket, 512).unwrap();
        let mut removed = Vec::new();
        assert_eq!(
            index.remove_cache(old, 1, |slot, _| removed.push(slot)),
            Ok(false)
        );
        assert_eq!(removed.len(), 1);
        assert!(
            index.get(PageSlot(0)).is_none() && index.get(PageSlot(1)).is_none(),
            "draining hides entries"
        );
        assert_eq!(index.add_cache(CacheIdx(3)), Err(Error::Busy));
        assert_eq!(
            index.remove_cache(old, 8, |slot, _| removed.push(slot)),
            Ok(false),
            "in-flight publication"
        );
        let written = index.write_complete(writing);
        drop(lease);
        assert_eq!(index.publish(written), Err(Error::Stale));
        assert_eq!(index.cache_bytes(CacheIdx(3)), 0);
        let new = index.add_cache(CacheIdx(3)).unwrap();
        assert_ne!(new, old);
        assert_eq!(index.reserve(PageSlot(4), old).unwrap_err(), Error::Stale);
        assert_eq!(index.remove_cache(old, 1, |_, _| {}), Err(Error::Stale));
        write(&mut index, &segments, 4, new, 512).unwrap();
        index.check_invariants();
    }

    #[test]
    fn failed_write_releases_reservation() {
        let segments = segments(2);
        let mut index = Slots::new(8, 8, 2).unwrap();
        let cache = index.add_cache(CacheIdx(0)).unwrap();
        let ticket = index.reserve(PageSlot(0), cache).unwrap();
        let Err((ticket, _)) = index.append(&segments, ticket, 100) else {
            panic!("unaligned length");
        };
        let (lease, writing) = index.append(&segments, ticket, 512).unwrap();
        index.write_failed(writing);
        drop(lease);
        assert!(index.is_empty() && !index.is_inflight(PageSlot(0)));
        index.check_invariants();
    }

    #[test]
    fn append_without_segment_table_consumes_no_space() {
        let segments = segments(2);
        let mut index = Slots::new(8, 8, 1).unwrap();
        let cache = index.add_cache(CacheIdx(0)).unwrap();
        let ticket = index.reserve(PageSlot(0), cache).unwrap();
        let Err((ticket, Error::InvalidConfiguration)) = index.append(&segments, ticket, 512)
        else {
            panic!("segment table smaller than the segments");
        };
        index.ensure_segments(segments.count()).unwrap();
        let (_lease, writing) = index.append(&segments, ticket, 512).unwrap();
        // The refused append reserved nothing: this record starts the segment.
        assert_eq!(writing.location.extent.offset(), 0);
    }

    #[test]
    fn clock_evicts_coldest_segment() {
        let segments = segments(4);
        let mut index = Slots::new(16, 16, 4).unwrap();
        let cache = index.add_cache(CacheIdx(0)).unwrap();
        // Fill three segments with two 2 KiB records each; the fourth stays open.
        for slot in 0..7 {
            write(&mut index, &segments, slot, cache, 2048).unwrap();
        }
        let seg = |index: &Slots, slot| index.get(PageSlot(slot)).unwrap().location.segment();
        let hot = seg(&index, 0);
        let middle = seg(&index, 2);
        let cold = seg(&index, 4);
        assert!(hot != middle && middle != cold);
        for _ in 0..10 {
            index.touch(PageSlot(0));
        }
        for _ in 0..5 {
            index.touch(PageSlot(2));
        }
        assert_eq!(segments.free_count(), 0);
        let mut removed = Vec::new();
        let budget = ReclaimBudget {
            free_reserve: 1,
            max_visits: 64,
            max_entries: 64,
        };
        index
            .reclaim(&segments, budget, |slot, _| removed.push(slot))
            .unwrap();
        removed.sort();
        assert_eq!(removed, [PageSlot(4), PageSlot(5)]);
        assert_eq!(segments.state(cold).unwrap(), SegmentState::Free);
        assert_eq!(index.segment_usage(cold), (0, 0));
        assert!(index.get(PageSlot(0)).is_some() && index.get(PageSlot(2)).is_some());
        // Already satisfied.
        index
            .reclaim(&segments, budget, |_, _| panic!("nothing to evict"))
            .unwrap();
        let none = ReclaimBudget {
            free_reserve: 0,
            ..budget
        };
        index
            .reclaim(&segments, none, |_, _| panic!("no reserve"))
            .unwrap();
        index.check_invariants();
    }

    #[test]
    fn segment_entries_walk_one_segment() {
        let segments = segments(4);
        let mut index = Slots::new(16, 16, 4).unwrap();
        let first = index.add_cache(CacheIdx(0)).unwrap();
        let second = index.add_cache(CacheIdx(1)).unwrap();
        for slot in 0..7 {
            let cache = if slot < 2 { second } else { first };
            write(&mut index, &segments, slot, cache, 2048).unwrap();
        }
        let target = index.get(PageSlot(0)).unwrap().location.segment();
        let mut walked: Vec<_> = index
            .segment_entries(target)
            .map(|(slot, view)| (slot, view.cache))
            .collect();
        walked.sort();
        assert_eq!(
            walked,
            [(PageSlot(0), CacheIdx(1)), (PageSlot(1), CacheIdx(1))]
        );
        assert_eq!(index.segment_entries(target).take(1).count(), 1);
        assert_eq!(index.segment_entries(SegmentId(99)).count(), 0);
        index.check_invariants();
    }

    #[test]
    fn eviction_waits_for_leases_and_budget() {
        let segments = segments(2);
        let mut index = Slots::new(16, 16, 2).unwrap();
        let cache = index.add_cache(CacheIdx(0)).unwrap();
        for slot in 0..2 {
            write(&mut index, &segments, slot, cache, 2048).unwrap();
        }
        // Seal segment 0 by rolling over into segment 1, keeping a read lease.
        write(&mut index, &segments, 2, cache, 2048).unwrap();
        let sealed = index.get(PageSlot(0)).unwrap().location;
        let lease = segments
            .lease(sealed.segment(), sealed.generation())
            .unwrap();
        let tight = ReclaimBudget {
            free_reserve: 1,
            max_visits: 64,
            max_entries: 1,
        };
        assert_eq!(index.reclaim(&segments, tight, |_, _| {}), Err(Error::Busy));
        assert_eq!(
            segments.state(sealed.segment()).unwrap(),
            SegmentState::Evicting
        );
        assert_eq!(
            index.reclaim(&segments, tight, |_, _| {}),
            Err(Error::Busy),
            "lease drains"
        );
        drop(lease);
        index.reclaim(&segments, tight, |_, _| {}).unwrap();
        assert_eq!(
            segments.state(sealed.segment()).unwrap(),
            SegmentState::Free
        );
        index.check_invariants();
    }

    /// Small deterministic PRNG (xorshift64*).
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    /// Reference model kept with plain maps.
    #[derive(Default)]
    struct Reference {
        stored: HashMap<u32, (u16, RecordLocation)>,
        inflight: HashMap<u32, u16>,
        writes: HashMap<u64, u32>,
        live: HashMap<u16, CacheKey>,
        draining: HashMap<u16, CacheKey>,
    }

    impl Reference {
        fn check(&self, index: &Slots, slots: u32, segments: u64) {
            index.check_invariants();
            for slot in 0..slots {
                let expected = self
                    .stored
                    .get(&slot)
                    .filter(|(cache, _)| self.live.contains_key(cache))
                    .map(|(cache, location)| EntryView {
                        cache: CacheIdx(*cache),
                        location: *location,
                    });
                assert_eq!(index.get(PageSlot(slot)), expected, "slot {slot}");
                assert_eq!(
                    index.is_inflight(PageSlot(slot)),
                    self.inflight.contains_key(&slot)
                );
            }
            for segment in 0..segments {
                let writing = self.writes.get(&segment).copied().unwrap_or(0) != 0;
                assert_eq!(
                    index.can_evict(SegmentId(segment)),
                    !writing,
                    "segment {segment}"
                );
            }
            for cache in 0..4u16 {
                let bytes: u64 = self
                    .stored
                    .values()
                    .filter(|(c, _)| *c == cache)
                    .map(|(_, location)| location.extent().length() as u64)
                    .sum();
                assert_eq!(index.cache_bytes(CacheIdx(cache)), bytes);
            }
            let occupied = self
                .stored
                .keys()
                .chain(self.inflight.keys())
                .collect::<BTreeSet<_>>()
                .len();
            assert_eq!(index.len(), occupied);
        }
    }

    fn run_model(seed: u64, steps: usize, seen: &mut [usize; 4]) {
        const SLOTS: u32 = 24;
        const CAPACITY: usize = 16;
        const SEGMENTS: usize = 6;
        let segments = segments(SEGMENTS);
        let mut index = Slots::new(SLOTS, CAPACITY, SEGMENTS).unwrap();
        let mut model = Reference::default();
        let mut rng = Rng(seed | 1);
        let mut tickets: Vec<SlotTicket> = Vec::new();
        let mut writing: Vec<(SegmentLease, Writing)> = Vec::new();
        for cache in 0..3u16 {
            model
                .live
                .insert(cache, index.add_cache(CacheIdx(cache)).unwrap());
        }
        for _ in 0..steps {
            match rng.below(10) {
                0 | 1 => {
                    let slot = rng.below(SLOTS as usize) as u32;
                    let cache = rng.below(4) as u16;
                    let key = model
                        .live
                        .get(&cache)
                        .or(model.draining.get(&cache))
                        .copied()
                        .unwrap_or(CacheKey {
                            idx: CacheIdx(cache),
                            generation: 99,
                        });
                    let occupied = model
                        .stored
                        .keys()
                        .chain(model.inflight.keys())
                        .collect::<BTreeSet<_>>()
                        .len();
                    let expected = if !model.live.contains_key(&cache) || model.live[&cache] != key
                    {
                        Err(Error::Stale)
                    } else if model.inflight.contains_key(&slot)
                        || (!model.stored.contains_key(&slot) && occupied >= CAPACITY)
                    {
                        Err(Error::Busy)
                    } else {
                        Ok(())
                    };
                    match index.reserve(PageSlot(slot), key) {
                        Ok(ticket) => {
                            assert_eq!(expected, Ok(()));
                            model.inflight.insert(slot, cache);
                            tickets.push(ticket);
                        }
                        Err(error) => assert_eq!(expected, Err(error)),
                    }
                }
                2 if !tickets.is_empty() => {
                    let ticket = tickets.swap_remove(rng.below(tickets.len()));
                    let length = 512 * (1 + rng.below(4));
                    match index.append(&segments, ticket, length) {
                        Ok((lease, w)) => {
                            *model.writes.entry(w.location().segment().0).or_default() += 1;
                            writing.push((lease, w));
                        }
                        Err((ticket, _)) => tickets.push(ticket),
                    }
                }
                3 | 4 if !writing.is_empty() => {
                    let (lease, w) = writing.swap_remove(rng.below(writing.len()));
                    let location = w.location();
                    let slot = w.ticket.slot.0;
                    *model.writes.get_mut(&location.segment().0).unwrap() -= 1;
                    let cache = model.inflight.remove(&slot).unwrap();
                    let written = index.write_complete(w);
                    drop(lease);
                    match index.publish(written) {
                        Ok(previous) => {
                            seen[0] += 1;
                            let old = model.stored.insert(slot, (cache, location));
                            assert_eq!(previous.map(|r| (r.cache.0, r.location)), old);
                        }
                        Err(error) => {
                            seen[3] += 1;
                            assert_eq!(error, Error::Stale);
                            assert!(!model.live.contains_key(&cache));
                        }
                    }
                }
                5 if !writing.is_empty() => {
                    let (lease, w) = writing.swap_remove(rng.below(writing.len()));
                    *model.writes.get_mut(&w.location().segment().0).unwrap() -= 1;
                    model.inflight.remove(&w.ticket.slot.0);
                    index.write_failed(w);
                    drop(lease);
                }
                6 if !tickets.is_empty() => {
                    let ticket = tickets.swap_remove(rng.below(tickets.len()));
                    model.inflight.remove(&ticket.slot.0);
                    index.cancel(ticket);
                }
                7 => {
                    let slot = rng.below(SLOTS as usize) as u32;
                    let removed = index.remove(PageSlot(slot));
                    let expected = model.stored.remove(&slot);
                    assert_eq!(removed.map(|r| (r.cache.0, r.location)), expected);
                }
                8 => {
                    index.touch(PageSlot(rng.below(SLOTS as usize) as u32));
                    let budget = ReclaimBudget {
                        free_reserve: 1 + rng.below(3),
                        max_visits: 1 + rng.below(8),
                        max_entries: rng.below(6),
                    };
                    let mut removed = Vec::new();
                    let _ = index.reclaim(&segments, budget, |slot, r| removed.push((slot, r)));
                    seen[1] += removed.len();
                    for (slot, r) in removed {
                        let expected = model.stored.remove(&slot.0).unwrap();
                        assert_eq!((r.cache.0, r.location), expected);
                    }
                }
                9 => {
                    let cache = rng.below(4) as u16;
                    if let Some(key) = model
                        .live
                        .remove(&cache)
                        .or_else(|| model.draining.remove(&cache))
                    {
                        let mut removed = Vec::new();
                        let done = index
                            .remove_cache(key, rng.below(4), |slot, r| removed.push((slot, r)))
                            .unwrap();
                        for (slot, r) in removed {
                            assert_eq!(r.cache.0, cache);
                            assert_eq!(
                                model.stored.remove(&slot.0).map(|(_, l)| l),
                                Some(r.location)
                            );
                        }
                        let remaining = model.stored.values().any(|(c, _)| *c == cache)
                            || model.inflight.values().any(|c| *c == cache);
                        assert_eq!(done, !remaining);
                        seen[2] += usize::from(done);
                        if !done {
                            model.draining.insert(cache, key);
                        }
                    } else {
                        let key = index.add_cache(CacheIdx(cache)).unwrap();
                        model.live.insert(cache, key);
                    }
                }
                _ => {}
            }
            // Draining caches settle once their last entry or publication is gone.
            model.draining.retain(|cache, _| {
                model.stored.values().any(|(c, _)| c == cache)
                    || model.inflight.values().any(|c| c == cache)
            });
            model.check(&index, SLOTS, SEGMENTS as u64);
        }
        for ticket in tickets {
            index.cancel(ticket);
        }
        for (lease, w) in writing {
            index.write_failed(w);
            drop(lease);
        }
        index.check_invariants();
    }

    #[test]
    fn randomized_against_reference() {
        let steps = if cfg!(miri) { 200 } else { 3000 };
        let seeds = if cfg!(miri) { 2 } else { 64 };
        let mut seen = [0; 4];
        for seed in 0..seeds {
            run_model(0x9E37_79B9_7F4A_7C15 ^ seed, steps, &mut seen);
        }
        // Published, evicted, caches removed, stale publications.
        assert!(cfg!(miri) || seen.iter().all(|n| *n > 0), "{seen:?}");
    }
}
