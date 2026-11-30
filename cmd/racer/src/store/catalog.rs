//! Identity mappings, segment lifecycle, and lease-fenced bounded value eviction.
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
use crate::runtime::HashMap;
use crate::runtime::HashSet;
use page_alloc::Extent;
use page_alloc::Generation;
use page_alloc::SegmentId;
use page_alloc::Segments;
use page_alloc::disk_index::HoldId;
use page_alloc::disk_index::PageSlot;
use racer_wire::control::KeyId;
use std::cell::Cell;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::SystemTime;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecordLocation {
    pub segment: SegmentId,
    pub generation: Generation,
    pub extent: Extent,
}

/// Published pages under live hard holds on one storage worker.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct HeldSnapshot {
    pub pages: u64,
    pub payload_bytes: u64,
    pub segments: u64,
}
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
pub struct Index {
    worker: WorkerId,

    metadata_capacity: usize,

    page_capacity: Cell<usize>,

    state: RefCell<State>,

    availability: Rc<crate::control::Availability>,

    reserved: Cell<usize>,

    /// Worker retention policy; startup wiring replaces it once.
    retention: RefCell<Rc<Retention>>,

    holds: RefCell<super::holds::Holds>,

    /// Cache-fill pins, charged against their own cap.
    pins: RefCell<super::pins::Pins>,

    /// Requested members examined by pin admission, excluding budget walks.
    #[cfg(test)]
    pin_member_visits: Cell<usize>,

    /// Bumped on every mutable borrow of `state` or `holds` through
    /// [`Self::state_mut`] and [`Self::holds_mut`]; see [`Self::generation`].
    generation: Cell<u64>,

    /// Keyring generation and age cursor of the unavailable-key sweep.
    key_sweep: Cell<(Option<u64>, Option<u64>)>,

    /// Worker time for freshness, retention scoring, and hold expiry.
    clock: racer_io::Clock,
}
use super::pages::Pages;
use super::pages::Walk;

/// Expired holds released before one capacity decision.
const HOLD_EXPIRY_BATCH: usize = 16;

/// Default page capacity before startup configuration.
const DEFAULT_PAGE_CAPACITY: usize = 65536;

/// Interned page slots: the page capacity plus headroom for held or pinned
/// pages that are not stored yet. Holds and pins are charged separately and
/// each may reserve up to its own percentage, so their headroom adds.
fn page_slots(capacity: usize, hold_percent: usize, pin_percent: usize) -> Result<u32> {
    capacity
        .checked_mul(hold_percent.saturating_add(pin_percent))
        .map(|held| held / 100)
        .and_then(|held| held.checked_add(capacity))
        .and_then(|slots| u32::try_from(slots).ok())
        .filter(|slots| *slots < u32::MAX)
        .ok_or(Error::InvalidConfiguration)
}

struct State {
    pages: Pages,

    metadata: HashMap<ObjectVersion, VersionMetadata>,

    order: VecDeque<ObjectVersion>,

    current: HashMap<ObjectId, CurrentVersion>,
}

enum PinAdmission {
    Reserved(super::pins::PinEpoch),
    /// Budgets fit, but ordinary cached entries must be reclaimed first.
    IndexFull,
}
impl State {
    fn new(slots: u32) -> Self {
        Self {
            pages: Pages::new(slots),
            metadata: HashMap::default(),
            order: VecDeque::new(),
            current: HashMap::default(),
        }
    }
}
/// Capacity ownership acquired before a disk SQE. [`Self::append`] then
/// reserves the page's index slot and its record, whose write in flight keeps
/// the segment from eviction. Drop, including cancellation of the persisting
/// future, releases all of it.
pub struct PageTicket {
    index: Rc<Index>,
    counted: bool,
    reservation: Option<super::pages::Reservation>,
    /// Append the record into the pinned segment class.
    pinned: bool,
}
impl Drop for PageTicket {
    fn drop(&mut self) {
        if std::mem::take(&mut self.counted) {
            self.index.reserved.set(self.index.reserved.get() - 1);
        }
        if let Some(reservation) = self.reservation.take() {
            self.index.state_mut().pages.release(reservation);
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
        if self.reservation.is_none() {
            // A pin released between ticket creation and append must not send
            // this record into the pinned class with no pin owning it.
            if self.pinned && !self.index.is_pinned(page) {
                self.pinned = false;
            }
            self.reservation = Some(self.index.state_mut().pages.reserve(page, self.pinned)?);
        }
        let pins = self.index.pins.borrow();
        let limit = (segments.count() * pins.percent / 100).min(
            segments
                .count()
                .saturating_sub(self.index.holds.borrow().free_reserve.max(1)),
        );
        self.index.state_mut().pages.set_pin_limit(limit)?;
        self.index.state_mut().pages.set_protection_limit(
            segments
                .count()
                .saturating_sub(self.index.holds.borrow().free_reserve.max(1)),
        )?;
        drop(pins);
        self.reservation
            .as_mut()
            .expect("reserved page")
            .append(segments, length)
    }

    /// Publish the completed write at the location [`Self::append`] returned.
    pub fn publish(mut self, page: PageId, entry: IndexedPage) -> Result<()> {
        if std::mem::take(&mut self.counted) {
            self.index.reserved.set(self.index.reserved.get() - 1);
        }
        let reservation = self.reservation.take();
        // Only tests publish a caller-chosen location through a ticket.
        #[cfg(not(any(test, feature = "dst")))]
        if reservation.is_none() {
            return Err(Error::InvalidConfiguration);
        }
        let index = self.index.clone();
        drop(self);
        index.publish_with(page, entry, reservation)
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
        let mut lengths: HashMap<&ObjectVersion, &VersionMetadata> = HashMap::default();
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
/// Per-byte segment value of one page; see
/// [`racer_core::cache::class_score`].
fn page_value(scoring: &crate::retention::Scoring<'_>, page: &PageId, heat: u32) -> u8 {
    let any = scoring.any_over_share();
    racer_core::cache::class_score(
        scoring.score(page, heat),
        any,
        any && scoring.over_share(&page.version.object.cache),
    )
}
impl Index {
    pub(super) fn bind_hold_segments(&self, segments: Rc<Segments>, free_reserve: usize) {
        let mut holds = self.holds_mut();
        holds.segments = Some(segments.clone());
        holds.free_reserve = free_reserve;
        self.pins.borrow_mut().segments = Some(segments);
    }

    /// Startup only. Cap hard holds as a percentage of both slots and index entries.
    /// The default is 50. One reserved page charges one whole segment.
    pub fn set_hold_capacity_percent(&self, percent: usize) -> Result<()> {
        self.expire_holds(usize::MAX);
        let mut holds = self.holds_mut();
        if percent > 100 || !holds.entries.is_empty() {
            return Err(Error::InvalidConfiguration);
        }
        let pin_percent = self.pins.borrow().percent;
        let slots = page_slots(self.page_capacity.get(), percent, pin_percent)?;
        self.state_mut().pages.resize(slots)?;
        holds.percent = percent;
        Ok(())
    }

    /// Startup only. Cap cache-fill pins as a percentage of both slots and
    /// segments. Zero rejects every pin. Pins never consume the spill cap.
    pub fn set_pin_capacity_percent(&self, percent: usize) -> Result<()> {
        self.expire_pins(usize::MAX);
        if percent > 100 || !self.pins.borrow().entries.is_empty() {
            return Err(Error::InvalidConfiguration);
        }
        let hold_percent = self.holds.borrow().percent;
        let slots = page_slots(self.page_capacity.get(), hold_percent, percent)?;
        self.state_mut().pages.resize(slots)?;
        self.pins.borrow_mut().percent = percent;
        Ok(())
    }

    /// Hold pages `0..pages` of `version` with one reader holder each.
    #[cfg(test)]
    pub fn reserve_hold(
        &self,
        version: &ObjectVersion,
        pages: usize,
        until: std::time::SystemTime,
    ) -> Result<()> {
        if pages > self.page_capacity.get() {
            return Err(Error::Overloaded);
        }
        self.reserve_hold_pages(
            version,
            &super::holds::HoldPages::prefix(pages as u64),
            until,
        )
        .map(drop)
    }

    /// Reserve exactly `pages` of `version` at HEAD, before fetching any payload.
    /// The set merges with any existing hold for the version, so earlier promises
    /// stay held and extension never shortens a deadline. Capacity is charged once
    /// per member page; cached members count toward that charge and become
    /// protected atomically, or this call fails unchanged. Cached pages outside
    /// the set are not pinned.
    ///
    /// Each call adds one reader holder to every page in `pages`, to be given
    /// back with [`Self::release_hold_pages`] and the returned epoch, which
    /// identifies this reservation.
    pub fn reserve_hold_pages(
        &self,
        version: &ObjectVersion,
        pages: &super::holds::HoldPages,
        until: std::time::SystemTime,
    ) -> Result<super::holds::HoldEpoch> {
        self.reserve_hold_inner(version, pages, until, true)
    }

    fn reserve_hold_inner(
        &self,
        version: &ObjectVersion,
        pages: &super::holds::HoldPages,
        until: std::time::SystemTime,
        add_holders: bool,
    ) -> Result<super::holds::HoldEpoch> {
        let monotonic = super::holds::Holds::deadline(until, &self.clock)?;
        if !self.available(&version.object.cache) {
            return Err(Error::MissingKey);
        }
        self.expire_holds(HOLD_EXPIRY_BATCH);
        let mut state = self.state_mut();
        let mut holds = self.holds_mut();
        // An expired entry that is not swept yet no longer holds anything.
        if holds
            .entries
            .get(version)
            .is_some_and(|hold| !hold.live(&self.clock))
        {
            holds.drop_version(&mut state.pages, version);
        }
        let segments = holds.segments.clone().ok_or(Error::InvalidConfiguration)?;
        let old = holds.entries.get(version);
        let members = old.map_or_else(|| pages.clone(), |hold| hold.pages.union(pages));
        // Empty sets need no disk guarantee or retained reservation entry.
        if members.is_empty() {
            return Ok(super::holds::HoldEpoch(state.pages.last_hold_id()));
        }
        let mut page = PageId {
            version: version.clone(),
            number: crate::model::PageNumber(0),
        };
        // Pages that join the hold, and how many of them charge capacity.
        let mut joining = Vec::new();
        let mut joining_unused = 0;
        for number in members.iter() {
            page.number = number;
            if let Some(location) = state.pages.location(&page) {
                segments
                    .validate(location.segment, location.generation, &location.extent)
                    .map_err(|_| Error::Overloaded)?;
            }
            if old.is_none_or(|hold| !hold.holders.contains_key(&number)) {
                joining_unused +=
                    usize::from(!state.pages.occupied(&page) && !state.pages.is_unused_held(&page));
                joining.push(page.clone());
            }
        }
        let total = holds
            .members
            .checked_add(joining.len())
            .ok_or(Error::Overloaded)?;
        let limit = (segments.count() * holds.percent / 100)
            .min(segments.count().saturating_sub(holds.free_reserve.max(1)))
            .min(self.page_capacity.get() * holds.percent / 100);
        if total > limit {
            return Err(Error::Overloaded);
        }
        if !joining.is_empty()
            && state.pages.protection_charge(&segments, &joining)?
                > segments.count().saturating_sub(holds.free_reserve.max(1))
        {
            return Err(Error::Overloaded);
        }
        if state.pages.len() + self.reserved.get() + state.pages.holds_unused() + joining_unused
            > self.page_capacity.get()
        {
            return Err(Error::Overloaded);
        }
        if add_holders
            && let Some(old) = old
            && pages.iter().any(|number| {
                old.holders
                    .get(&number)
                    .is_some_and(|holder| holder.count == u32::MAX)
            })
        {
            return Err(Error::Overloaded);
        }
        let until = old.map_or(until, |hold| hold.until.max(until));
        let monotonic = old.map_or(monotonic, |hold| hold.monotonic.max(monotonic));
        let now = holds.at(self.clock.now());
        let deadline = holds.at(monotonic);
        if let Some(old) = old
            && monotonic > old.monotonic
        {
            for id in &old.ids {
                state.pages.extend_hold(*id, deadline, now)?;
            }
        }
        let joined = if joining.is_empty() {
            None
        } else {
            Some(state.pages.hold(&joining, deadline, now)?)
        };
        let epoch = super::holds::HoldEpoch(state.pages.last_hold_id());
        holds.members += joining.len();
        let hold = holds
            .entries
            .entry(version.clone())
            .or_insert_with(|| super::holds::Hold {
                until,
                monotonic,
                pages: super::holds::HoldPages::default(),
                holders: HashMap::default(),
                ids: Vec::new(),
                active: Rc::new(Cell::new(0)),
            });
        hold.until = until;
        hold.monotonic = monotonic;
        hold.pages = members;
        if let Some((id, slots)) = joined {
            hold.ids.push(id);
            for (page, slot) in joining.iter().zip(slots) {
                hold.holders.insert(
                    page.number,
                    super::holds::PageHolders {
                        count: 0,
                        since: epoch,
                        slot,
                    },
                );
            }
            holds.owners.insert(id, version.clone());
        }
        if add_holders {
            let hold = holds.entries.get_mut(version).expect("inserted hold");
            for number in pages.iter() {
                hold.holders.get_mut(&number).expect("member").count += 1;
            }
        }
        Ok(epoch)
    }

    /// Reserve `pages` of `version` for one cache fill. Pins are charged
    /// against `RACER_PINNED_SEGMENT_PERCENT`, not the spill cap. The set
    /// merges with earlier pins of the same fill and version; every call adds
    /// one reader holder to each requested page.
    /// Pin or joint protection budget exhaustion is `Overloaded`. Shared index
    /// pressure that bounded reclaim cannot resolve is `Unavailable` instead.
    pub fn reserve_pin_pages(
        self: &Rc<Self>,
        fill: super::pins::FillId,
        version: &ObjectVersion,
        pages: &super::holds::HoldPages,
        until: std::time::SystemTime,
    ) -> Result<super::pins::PinEpoch> {
        match self.reserve_pin_admission(fill, version, pages, until)? {
            PinAdmission::Reserved(epoch) => return Ok(epoch),
            PinAdmission::IndexFull => {}
        }
        let segments = self
            .pins
            .borrow()
            .segments
            .clone()
            .ok_or(Error::InvalidConfiguration)?;
        let reserve = self.holds.borrow().free_reserve;
        // Only index pressure reaches here: a pin-budget rejection must not
        // evict ordinary pages. Reclaim is bounded like a normal cache write.
        match SegmentClock::new(self.clone(), segments, reserve).reclaim_entries() {
            Ok(()) | Err(Error::Overloaded) => {}
            Err(error) => return Err(error),
        }
        match self.reserve_pin_admission(fill, version, pages, until)? {
            PinAdmission::Reserved(epoch) => Ok(epoch),
            PinAdmission::IndexFull => Err(Error::Unavailable),
        }
    }

    fn reserve_pin_admission(
        &self,
        fill: super::pins::FillId,
        version: &ObjectVersion,
        pages: &super::holds::HoldPages,
        until: std::time::SystemTime,
    ) -> Result<PinAdmission> {
        let monotonic = super::pins::Pins::deadline(until, &self.clock)?;
        if !self.available(&version.object.cache) {
            return Err(Error::MissingKey);
        }
        self.expire_pins(HOLD_EXPIRY_BATCH);
        let free_reserve = self.holds.borrow().free_reserve;
        let mut state = self.state_mut();
        let mut pins = self.pins.borrow_mut();
        let key = (fill, version.clone());
        // An expired entry that is not swept yet no longer pins anything.
        if pins
            .entries
            .get(&key)
            .is_some_and(|pin| !pin.live(&self.clock))
        {
            pins.drop_key(&mut state.pages, &key);
        }
        let segments = pins.segments.clone().ok_or(Error::InvalidConfiguration)?;
        let old = pins.entries.get(&key);
        let previous_deadline = old.map(|pin| pin.monotonic);
        if pages.is_empty() && old.is_none() {
            return Ok(PinAdmission::Reserved(super::pins::PinEpoch(
                state.pages.last_hold_id(),
            )));
        }
        let mut page = PageId {
            version: version.clone(),
            number: crate::model::PageNumber(0),
        };
        let mut joining = Vec::new();
        let mut joining_unused = 0;
        // Existing members already own their disk holds. Examine only the
        // request, not the growing fill/version membership on every page.
        for number in pages.iter() {
            #[cfg(test)]
            self.pin_member_visits.set(self.pin_member_visits.get() + 1);
            page.number = number;
            let location = state.pages.location(&page);
            if let Some(location) = &location {
                segments
                    .validate(location.segment, location.generation, &location.extent)
                    .map_err(|_| Error::Overloaded)?;
            }
            if old.is_none_or(|pin| !pin.holders.contains_key(&number)) {
                joining_unused +=
                    usize::from(!state.pages.occupied(&page) && !state.pages.is_unused_held(&page));
                joining.push(page.clone());
            }
        }
        // Pin membership may use its own share of the page index, and a new
        // reservation must leave a pinned segment of allocation headroom.
        let page_limit = self.page_capacity.get() * pins.percent / 100;
        if pins.percent == 0
            || pins
                .members
                .checked_add(joining.len())
                .ok_or(Error::Overloaded)?
                > page_limit
        {
            return Err(Error::Overloaded);
        }
        let free_reserve = free_reserve.max(1);
        let segment_limit = (segments.count() * pins.percent / 100)
            .min(segments.count().saturating_sub(free_reserve));
        if !joining.is_empty() {
            let projected = state.pages.pin_charge(&segments, &joining)?;
            if projected > segment_limit {
                return Err(Error::Overloaded);
            }
            if state.pages.protection_charge(&segments, &joining)?
                > segments.count().saturating_sub(free_reserve)
            {
                return Err(Error::Overloaded);
            }
        }
        if let Some(old) = old
            && pages.iter().any(|number| {
                old.holders
                    .get(&number)
                    .is_some_and(|holder| holder.count == u32::MAX)
            })
        {
            return Err(Error::Overloaded);
        }
        // Keep index pressure distinct from pin-budget or holder overflow.
        if state.pages.len() + self.reserved.get() + state.pages.holds_unused() + joining_unused
            > self.page_capacity.get()
        {
            return Ok(PinAdmission::IndexFull);
        }
        let until = old.map_or(until, |pin| pin.until.max(until));
        let monotonic = old.map_or(monotonic, |pin| pin.monotonic.max(monotonic));
        // Pin disk holds never expire through the spill path: the pin table
        // owns their lifetime, so `expire_holds` cannot release a live pin's
        // page slots. Release and pin expiry call `Pages::release_hold`.
        let joined = if joining.is_empty() {
            None
        } else {
            Some(state.pages.hold_pinned(
                &joining,
                page_alloc::disk_index::Monotonic(u64::MAX),
                page_alloc::disk_index::Monotonic(0),
            )?)
        };
        let epoch = super::pins::PinEpoch(state.pages.last_hold_id());
        pins.members += joining.len();
        pins.note_members(fill, version, &joining);
        let counted: Vec<_> = joining
            .iter()
            .map(|page| state.pages.location(page).map(|location| location.segment))
            .collect();
        let mut joined = joined;
        {
            let pin = pins
                .entries
                .entry(key.clone())
                .or_insert_with(|| super::pins::Pin {
                    until,
                    monotonic,
                    pages: std::collections::BTreeSet::new(),
                    holders: HashMap::default(),
                    ids: HashSet::default(),
                });
            pin.until = until;
            pin.monotonic = monotonic;
            if let Some((id, slots)) = joined.take() {
                pin.ids.insert(id);
                for ((page, slot), counted) in joining.iter().zip(slots).zip(&counted) {
                    pin.pages.insert(page.number);
                    pin.holders.insert(
                        page.number,
                        super::pins::PinHolder {
                            count: 0,
                            since: epoch,
                            slot,
                            counted: *counted,
                        },
                    );
                }
            }
            for number in pages.iter() {
                pin.holders.get_mut(&number).expect("member").count += 1;
            }
        }
        pins.note_deadline(&key, previous_deadline, monotonic);
        if let Some((id, _)) = joined {
            pins.owners.insert(id, (fill, version.clone()));
        }
        for segment in counted.into_iter().flatten() {
            *pins.segment_pages.entry(segment).or_insert(0) += 1;
            // A resident page pins its existing segment immediately, so the
            // budget sees the same segments a stored pinned page would charge.
            segments
                .pin_segment(segment)
                .expect("validated resident pin must reference a live segment");
        }
        Ok(PinAdmission::Reserved(epoch))
    }

    /// Renew a live pin without adding holders. An unknown or expired pin is
    /// `Unavailable`, like [`Self::extend_hold`].
    pub fn renew_pin(
        &self,
        fill: super::pins::FillId,
        version: &ObjectVersion,
        until: std::time::SystemTime,
    ) -> Result<()> {
        let monotonic = super::pins::Pins::deadline(until, &self.clock)?;
        if !self.available(&version.object.cache) {
            return Err(Error::MissingKey);
        }
        let now = self.clock.now();
        let key = (fill, version.clone());
        let mut pins = self.pins.borrow_mut();
        let pin = pins
            .entries
            .get_mut(&key)
            .filter(|pin| now < pin.monotonic)
            .ok_or(Error::Unavailable)?;
        let previous = pin.monotonic;
        let until = pin.until.max(until);
        let monotonic = previous.max(monotonic);
        if pin.until == until && previous == monotonic {
            return Ok(());
        }
        // Renewal only updates an existing live entry. Re-entering reservation
        // could sweep this entry after a second clock observation and recreate
        // its pages without any reader holders.
        let _state = self.state_mut();
        pin.until = until;
        pin.monotonic = monotonic;
        pins.note_deadline(&key, Some(previous), monotonic);
        Ok(())
    }

    /// Drop one holder from each of `pages` taken under `epoch`. Pages that
    /// are not members are ignored; a stale epoch cannot drop a newer pin.
    pub fn release_pin_pages(
        &self,
        fill: super::pins::FillId,
        version: &ObjectVersion,
        pages: &super::holds::HoldPages,
        epoch: super::pins::PinEpoch,
    ) {
        let key = (fill, version.clone());
        let mut state = self.state_mut();
        let mut pins = self.pins.borrow_mut();
        let Some(pin) = pins.entries.get_mut(&key) else {
            return;
        };
        let mut released = Vec::new();
        for number in pages.iter() {
            if let Some(holder) = pin
                .holders
                .get_mut(&number)
                .filter(|holder| holder.since <= epoch)
            {
                holder.count -= 1;
                if holder.count == 0 {
                    released.push(number);
                }
            }
        }
        if !released.is_empty() {
            pins.drop_holders(&mut state.pages, &key, &released);
        }
    }

    /// Whether a live pin covers `page`, stored or not.
    pub fn is_pinned(&self, page: &PageId) -> bool {
        self.pins.borrow().is_pinned(page, &self.clock)
    }

    /// Pin expiry for a page, or `None` when it is not pinned.
    pub fn pin_expiry(&self, page: &PageId) -> Option<std::time::SystemTime> {
        self.pins.borrow().expiry(page, &self.clock)
    }

    /// Bytes this worker may dedicate to pins at its configured percentage.
    /// The controller subtracts what is already pinned to report headroom.
    pub fn pin_capacity_bytes(&self) -> u64 {
        self.disk_capacity()
            .saturating_mul(self.pins.borrow().percent as u64)
            / 100
    }

    /// Release up to `budget` expired pins. Runs on the same maintenance path
    /// as [`Self::expire_holds`].
    pub fn expire_pins(&self, budget: usize) {
        // Inspect only the earliest expiry and deferred-clear index before
        // borrowing state mutably: an idle turn must preserve checkpoint skip.
        if !self.pins.borrow().maintenance_due(self.clock.now(), budget) {
            return;
        }
        let mut state = self.state_mut();
        let mut pins = self.pins.borrow_mut();
        pins.expire(&mut state.pages, &self.clock, budget, |_| {});
    }

    /// Release up to `budget` expired holds. Runs every maintenance turn and,
    /// with a small budget, before capacity decisions.
    pub fn expire_holds(&self, budget: usize) {
        // Checked first so an idle turn does not count as a mutation.
        if self.holds.borrow().entries.is_empty() {
            return;
        }
        let mut state = self.state_mut();
        let mut holds = self.holds_mut();
        let now = holds.at(self.clock.now());
        let mut expired = Vec::new();
        state.pages.expire_holds(now, budget, |id| expired.push(id));
        for id in expired {
            holds.forget(id);
        }
    }

    /// Active reservation deadline, not proof that every requested page is on disk.
    pub fn hold_expiry(&self, version: &ObjectVersion) -> Option<std::time::SystemTime> {
        self.holds
            .borrow()
            .entries
            .get(version)
            .filter(|hold| hold.live(&self.clock))
            .map(|hold| hold.until)
    }

    /// Scan only bounded hold locations, not the full page index or payloads.
    /// Scratch space contains distinct segment IDs, bounded by held publications.
    pub fn held_snapshot(&self) -> HeldSnapshot {
        let holds = self.holds.borrow();
        let state = self.state.borrow();
        let mut snapshot = HeldSnapshot::default();
        let mut segments = HashSet::default();
        for (version, hold) in holds
            .entries
            .iter()
            .filter(|(_, hold)| hold.live(&self.clock))
        {
            let mut page = PageId {
                version: version.clone(),
                number: crate::model::PageNumber(0),
            };
            for number in hold.pages.iter() {
                page.number = number;
                let Some(entry) = state.pages.get(&page) else {
                    continue;
                };
                let Ok(bytes) = entry.metadata.page_length_in(&page, entry.page_size) else {
                    continue;
                };
                snapshot.pages = snapshot.pages.saturating_add(1);
                snapshot.payload_bytes = snapshot.payload_bytes.saturating_add(u64::from(bytes));
                segments.insert(entry.location.segment);
            }
        }
        snapshot.segments = segments.len() as u64;
        snapshot
    }

    /// Extend an existing reservation without adding page capacity.
    pub fn extend_hold(&self, version: &ObjectVersion, until: std::time::SystemTime) -> Result<()> {
        let pages = self
            .holds
            .borrow()
            .entries
            .get(version)
            .filter(|hold| hold.live(&self.clock))
            .map(|hold| hold.pages.clone())
            .ok_or(Error::Unavailable)?;
        // Extension renews the deadline only; it adds no holders.
        self.reserve_hold_inner(version, &pages, until, false)
            .map(drop)
    }

    /// Test helper: drop every unpublished member of `version`'s hold, with
    /// all its holders. Published members keep theirs.
    #[cfg(test)]
    pub fn release_hold(&self, version: &ObjectVersion) -> Result<()> {
        let mut state = self.state_mut();
        let mut holds = self.holds_mut();
        let Some(hold) = holds.entries.get(version) else {
            return Ok(());
        };
        if hold.active.get() != 0 {
            return Err(Error::Overloaded);
        }
        let mut page = PageId {
            version: version.clone(),
            number: crate::model::PageNumber(0),
        };
        let unpublished: Vec<_> = hold
            .pages
            .iter()
            .filter(|number| {
                page.number = *number;
                !state.pages.contains_key(&page)
            })
            .collect();
        Self::drop_members(&mut state, &mut holds, version, &unpublished);
        Ok(())
    }

    /// Remove `numbers` from `version`'s hold with all their holders.
    fn drop_members(
        state: &mut State,
        holds: &mut super::holds::Holds,
        version: &ObjectVersion,
        numbers: &[crate::model::PageNumber],
    ) {
        let Some(hold) = holds.entries.get_mut(version) else {
            return;
        };
        // Batch the released slots per disk hold so each hold is touched once.
        let mut released: Vec<(HoldId, PageSlot)> = Vec::new();
        for number in numbers {
            if let Some(holder) = hold.holders.remove(number) {
                released.push((holder.since.0, holder.slot));
            }
        }
        released.sort_unstable();
        let slots: Vec<PageSlot> = released.iter().map(|(_, slot)| *slot).collect();
        let mut gone = Vec::new();
        let mut start = 0;
        while start < released.len() {
            let id = released[start].0;
            let end = start + released[start..].partition_point(|(held, _)| *held == id);
            if !state.pages.release_hold_slots(id, &slots[start..end]) {
                gone.push(id);
            }
            start = end;
        }
        if !gone.is_empty() {
            hold.ids.retain(|held| gone.binary_search(held).is_err());
        }
        let holders = &hold.holders;
        let before = hold.pages.len();
        hold.pages.retain(|page| holders.contains_key(&page));
        let removed = before - hold.pages.len();
        let empty = hold.pages.is_empty();
        holds.members -= removed;
        for id in gone {
            holds.owners.remove(&id);
        }
        if empty {
            holds.drop_version(&mut state.pages, version);
        }
    }

    /// Drop one holder from each of `pages` taken under `epoch`. A page whose count reaches zero
    /// leaves the hold, returns its charged capacity and becomes evictable like
    /// any other cached page. Pages that are not members are ignored, so a
    /// release after expiry or [`Self::release_hold`] is a no-op. A page that
    /// joined the hold after `epoch` was issued (it left and was reserved again,
    /// or the entry expired, was released or restored) is skipped, so a stale
    /// release cannot drop a later reservation's holder. Releasing a
    /// page whose held write is still in flight is allowed; that write then
    /// publishes as an ordinary cached page.
    pub fn release_hold_pages(
        &self,
        version: &ObjectVersion,
        pages: &super::holds::HoldPages,
        epoch: super::holds::HoldEpoch,
    ) {
        let mut state = self.state_mut();
        let mut holds = self.holds_mut();
        let Some(hold) = holds.entries.get_mut(version) else {
            return;
        };
        let mut released = Vec::new();
        for number in pages.iter() {
            if let Some(holder) = hold
                .holders
                .get_mut(&number)
                .filter(|holder| holder.since <= epoch)
            {
                holder.count -= 1;
                if holder.count == 0 {
                    released.push(number);
                }
            }
        }
        if !released.is_empty() {
            Self::drop_members(&mut state, &mut holds, version, &released);
        }
    }

    /// Epoch of the latest reservation that added members to `version`'s hold.
    #[cfg(test)]
    pub fn hold_epoch(&self, version: &ObjectVersion) -> Option<super::holds::HoldEpoch> {
        self.holds
            .borrow()
            .entries
            .get(version)
            .and_then(|hold| hold.ids.iter().max().copied())
            .map(super::holds::HoldEpoch)
    }

    /// Holder count of `page` in a live hold, or zero when it is not held.
    pub fn hold_holders(&self, page: &PageId) -> u32 {
        self.holds
            .borrow()
            .entries
            .get(&page.version)
            .filter(|hold| hold.live(&self.clock))
            .and_then(|hold| hold.holders.get(&page.number).map(|holder| holder.count))
            .unwrap_or(0)
    }

    /// Whether `page` is a member of a live spill hold or fill pin, published
    /// or not. Pinned pages are protected like held ones by key sweeps, the
    /// writer queue, and victim selection.
    pub fn is_held(&self, page: &PageId) -> bool {
        self.holds
            .borrow()
            .entries
            .get(&page.version)
            .is_some_and(|hold| hold.live(&self.clock) && hold.pages.contains(page.number))
            || self.is_pinned(page)
    }

    pub(super) fn protect_hold(&self, version: &ObjectVersion) -> Result<super::holds::HoldGuard> {
        let holds = self.holds.borrow();
        let hold = holds
            .entries
            .get(version)
            .filter(|hold| hold.live(&self.clock))
            .ok_or(Error::Unavailable)?;
        hold.active
            .set(hold.active.get().checked_add(1).ok_or(Error::Overloaded)?);
        Ok(super::holds::HoldGuard(hold.active.clone()))
    }

    /// Deadline of a published held page. A HEAD reservation alone returns None.
    pub fn held_page_expiry(&self, page: &PageId) -> Option<std::time::SystemTime> {
        if !self.state.borrow().pages.contains_key(page) {
            return None;
        }
        let holds = self.holds.borrow();
        if let Some(hold) = holds
            .entries
            .get(&page.version)
            .filter(|hold| hold.live(&self.clock) && hold.pages.contains(page.number))
        {
            return Some(hold.until);
        }
        drop(holds);
        self.pin_expiry(page)
    }

    /// Held pages that are neither stored nor being written.
    fn held_unused(state: &State) -> usize {
        state.pages.holds_unused()
    }

    #[cfg(test)]
    fn hold_unused(&self) -> usize {
        self.expire_holds(usize::MAX);
        Self::held_unused(&self.state.borrow())
    }

    /// Whether `page` is held and charged to [`Self::hold_unused`], so
    /// writing it consumes held capacity instead of a free slot.
    fn hold_available(state: &State, page: &PageId) -> bool {
        state.pages.is_unused_held(page)
    }

    /// Append every live published hold as (page, remaining duration). The
    /// remaining time comes from the monotonic deadline only, so a wall-clock
    /// step can neither extend nor shorten a hold across a restart.
    pub(super) fn snapshot_holds(
        &self,
        out: &mut Vec<(PageId, std::time::Duration)>,
        remaining: &mut usize,
    ) -> Result<()> {
        let holds = self.holds.borrow();
        let state = self.state.borrow();
        let now = self.clock.now();
        for (version, hold) in holds
            .entries
            .iter()
            .filter(|(_, hold)| hold.live(&self.clock))
        {
            let ttl = hold.monotonic.saturating_duration_since(now);
            for number in hold.pages.iter() {
                let page = PageId {
                    version: version.clone(),
                    number,
                };
                if !state.pages.contains_key(&page) {
                    continue;
                }
                *remaining = remaining
                    .checked_sub(super::checkpoint::HELD_RECORD_BYTES)
                    .ok_or(Error::Overloaded)?;
                out.push((page, ttl));
            }
        }
        Ok(())
    }

    /// Drop every hold.
    fn clear_holds(&self) {
        let mut state = self.state_mut();
        let mut holds = self.holds_mut();
        let versions: Vec<_> = holds.entries.keys().cloned().collect();
        for version in versions {
            holds.drop_version(&mut state.pages, &version);
        }
    }

    /// Rebuild holds from checkpointed remaining durations, measured from now.
    /// Holder identities do not survive restart; each restored page keeps
    /// one reader holder until expiry or `release_hold_pages`.
    pub(super) fn restore_holds(&self, held: &[(PageId, std::time::Duration)]) -> Result<()> {
        self.clear_holds();
        let wall = self.clock.wall_now();
        let now = self.clock.now();
        // Collect each version's stored pages and latest deadline.
        let mut versions: HashMap<
            ObjectVersion,
            (std::time::SystemTime, std::time::Instant, Vec<PageId>),
        > = HashMap::default();
        let mut state = self.state_mut();
        for (page, ttl) in held {
            if !state.pages.contains_key(page) {
                continue;
            }
            let (Some(until), Some(monotonic)) = (wall.checked_add(*ttl), now.checked_add(*ttl))
            else {
                continue;
            };
            let entry = versions
                .entry(page.version.clone())
                .or_insert_with(|| (until, monotonic, Vec::new()));
            entry.0 = entry.0.max(until);
            entry.1 = entry.1.max(monotonic);
            entry.2.push(page.clone());
        }
        let mut holds = self.holds_mut();
        let at = holds.at(now);
        for (version, (until, monotonic, pages)) in versions {
            let (id, slots) = state.pages.hold(&pages, holds.at(monotonic), at)?;
            let since = super::holds::HoldEpoch(id);
            let holders: HashMap<_, _> = pages
                .iter()
                .zip(slots)
                .map(|(page, slot)| {
                    (
                        page.number,
                        super::holds::PageHolders {
                            count: 1,
                            since,
                            slot,
                        },
                    )
                })
                .collect();
            let members: super::holds::HoldPages = pages.iter().map(|page| page.number).collect();
            holds.members += members.len();
            holds.owners.insert(id, version.clone());
            holds.entries.insert(
                version,
                super::holds::Hold {
                    until,
                    monotonic,
                    pages: members,
                    holders,
                    ids: vec![id],
                    active: Rc::new(Cell::new(0)),
                },
            );
        }
        Ok(())
    }

    pub(super) fn validate_restored_holds(
        &self,
        snapshot: &IndexSnapshot,
        held: &[(PageId, std::time::Duration)],
        segment_count: usize,
    ) -> Result<()> {
        let pages: HashSet<&PageId> = snapshot.entries.iter().map(|(page, _)| page).collect();
        let mut count = 0;
        for (page, ttl) in held {
            if ttl.is_zero() || *ttl > super::holds::MAX_HOLD_TTL {
                return Err(Error::InvalidConfiguration);
            }
            count += usize::from(pages.contains(page));
        }
        let holds = self.holds.borrow();
        let limit = (segment_count * holds.percent / 100)
            .min(segment_count.saturating_sub(holds.free_reserve.max(1)))
            .min(self.page_capacity.get() * holds.percent / 100);
        if count > limit || (count != 0 && holds.segments.is_none()) {
            return Err(Error::Overloaded);
        }
        Ok(())
    }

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
                page_slots(
                    DEFAULT_PAGE_CAPACITY,
                    super::holds::DEFAULT_HOLD_PERCENT,
                    super::pins::DEFAULT_PIN_PERCENT,
                )
                .expect("default page slots"),
            )),
            availability,
            reserved: Cell::new(0),
            retention: RefCell::new(Rc::new(
                Retention::new(256 * 1024, clock.clone()).expect("valid bounded retention"),
            )),
            holds: RefCell::new(super::holds::Holds::new(&clock)),
            pins: RefCell::new(super::pins::Pins::new(&clock)),
            #[cfg(test)]
            pin_member_visits: Cell::new(0),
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

    /// Mutable holds; counted like [`Self::state_mut`].
    fn holds_mut(&self) -> std::cell::RefMut<'_, super::holds::Holds> {
        self.generation.set(self.generation.get().wrapping_add(1));
        self.holds.borrow_mut()
    }

    /// Mutation generation: changes whenever page, metadata or hold state may
    /// have changed. Equal values mean an unchanged checkpoint image, apart
    /// from hold TTLs, which callers check with [`Self::has_holds`].
    pub fn generation(&self) -> u64 {
        self.generation.get()
    }

    /// Whether any hold entry, live or not yet swept, exists.
    pub fn has_holds(&self) -> bool {
        !self.holds.borrow().entries.is_empty()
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
        let size = self.state.borrow().pages.page_size().get();
        let pages = (self.page_capacity.get() as u64).saturating_mul(size);
        self.holds
            .borrow()
            .segments
            .as_ref()
            .map_or(pages, |segments| {
                pages.min((segments.count() as u64).saturating_mul(segments.segment_bytes()))
            })
    }
    /// Startup only: key page interning from the worker's random source,
    /// so production hashing is unpredictable and simulation replays.
    pub fn seed_page_hash(&self, rng: &racer_io::Rng) -> Result<()> {
        let mut key = [0; 16];
        rng.fill(&mut key).map_err(|_| Error::Unavailable)?;
        self.state_mut()
            .pages
            .set_hash_key(page_alloc::intern::KeyedState::from_bytes(key))
    }
    pub fn page_capacity(&self) -> usize {
        self.page_capacity.get()
    }
    pub fn set_page_capacity(&self, capacity: usize) -> Result<()> {
        self.expire_holds(usize::MAX);
        let state = self.state.borrow();
        let used = state.pages.len() + self.reserved.get() + Self::held_unused(&state);
        drop(state);
        if capacity == 0 || capacity < used {
            return Err(Error::InvalidConfiguration);
        }
        let slots = page_slots(
            capacity,
            self.holds.borrow().percent,
            self.pins.borrow().percent,
        )?;
        self.state_mut().pages.resize(slots)?;
        self.page_capacity.set(capacity);
        Ok(())
    }
    pub fn lookup(&self, page: &PageId) -> Result<Option<IndexedPage>> {
        Ok(self
            .state
            .borrow()
            .pages
            .get(page)
            .filter(|e| self.availability.page(&page.version.object.cache, e.key_id))
            .map(super::pages::PageView::into_entry))
    }
    /// Allocation-free capacity preflight, not a slot reservation. Replacements
    /// remain admissible at capacity; new pages require an existing free slot.
    pub fn preflight_capacity(&self, page: &PageId) -> Result<()> {
        self.expire_holds(HOLD_EXPIRY_BATCH);
        let state = self.state.borrow();
        if state.pages.contains_key(page)
            || state.pages.len() + self.reserved.get() + Self::held_unused(&state)
                < self.page_capacity.get()
            || Self::hold_available(&state, page)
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
            self.state.borrow().pages.len() == 0,
            "install retention before publishing pages"
        );
        *self.retention.borrow_mut() = retention;
    }
    /// Record a disk read of `page`, raising its segment's retention heat.
    pub fn touch(&self, page: &PageId) {
        // Heat only steers retention scoring; checkpoints never record it.
        self.state_cursor().pages.touch(page);
    }
    /// Reserve one potential new mapping for `page`. A full index returns
    /// `Overloaded`; the caller frees entries with
    /// [`SegmentClock::reclaim_entries`], which evicts whole segments by score,
    /// so over-share caches lose space first. Replacement writes also reserve:
    /// concurrent invalidation may remove the old mapping while the SQE is in
    /// flight.
    pub(super) fn reserve_page_for(self: &Rc<Self>, page: &PageId) -> Result<PageTicket> {
        self.expire_holds(HOLD_EXPIRY_BATCH);
        let state = self.state.borrow();
        // A held page charged to the hold moves that charge to the ticket
        // here, and to its in-flight disk entry once appended.
        let held = Self::hold_available(&state, page);
        // A page filled after its pin was reserved is appended into the
        // pinned segment class.
        let pinned = self.is_pinned(page);
        if state.pages.len() + self.reserved.get() + Self::held_unused(&state) - usize::from(held)
            >= self.page_capacity.get()
        {
            return Err(Error::Overloaded);
        }
        drop(state);
        self.reserved.set(self.reserved.get() + 1);
        Ok(PageTicket {
            index: self.clone(),
            counted: true,
            reservation: None,
            pinned,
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
        mut reservation: Option<super::pages::Reservation>,
    ) -> Result<()> {
        let result = self.try_publish(page, entry, &mut reservation);
        if let Some(reservation) = reservation {
            self.state_mut().pages.release(reservation);
        }
        result
    }
    fn try_publish(
        &self,
        page: PageId,
        entry: IndexedPage,
        reservation: &mut Option<super::pages::Reservation>,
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
        if !state.pages.contains_key(&page)
            && state.pages.len() + self.reserved.get() + Self::held_unused(&state)
                - usize::from(Self::hold_available(&state, &page))
                >= self.page_capacity.get()
        {
            return Err(Error::Overloaded);
        }
        let payload = self
            .retention()
            .indexed_payload(&page.version.object.cache, payload_bytes);
        let pinned = self.is_pinned(&page);
        let segment = entry.location.segment;
        let stored_page = page.clone();
        let inserted = match reservation.take() {
            Some(reservation) => state.pages.publish(reservation, &page, entry),
            None => state.pages.insert(page.clone(), entry).map(|()| true),
        };
        if inserted != Ok(true) {
            return inserted.map(drop);
        }
        state.pages.charge(&page, payload);
        if pinned {
            self.pins
                .borrow_mut()
                .note_stored(&stored_page, segment, &self.clock);
        }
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
            .or_else(|| s.pages.version(version))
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
        s.current.remove(&metadata.version.object);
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
    /// Held pages are kept; their hold decides their lifetime. Returns the
    /// number of pages removed.
    pub fn sweep_unavailable(&self, budget: usize) -> usize {
        let generation = self.availability.key_generation();
        let (known, mut cursor) = self.key_sweep.get();
        if generation != known {
            cursor = Some(0);
        }
        let Some(after) = cursor else {
            return 0;
        };
        let (next, visited) =
            self.state_cursor()
                .pages
                .walk(Walk::KeySweep, after, budget, |view| {
                    Some(
                        (!self
                            .availability
                            .page(&view.page.version.object.cache, view.key_id)
                            && !self.is_held(view.page))
                        .then(|| (view.page.clone(), view.location.clone())),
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
        if s.pages.remove(page, Some(location)) {
            self.pins.borrow_mut().note_removed(page, location.segment);
        }
    }
    pub fn snapshot(&self) -> Result<IndexSnapshot> {
        let s = self.state.borrow();
        Ok(IndexSnapshot {
            entries: s.pages.iter().map(|view| view.into_owned()).collect(),
            metadata: s.metadata.values().cloned().collect(),
        })
    }
    /// Resumable publish-order walk for ownership refresh. Token 0 restarts at
    /// the oldest page; pass back the returned token to continue. Removals are
    /// safe omissions; a replaced page is visited again at the tail.
    pub fn snapshot_pages(&self, after: u64, limit: usize) -> (u64, Vec<(PageId, IndexedPage)>) {
        self.state_cursor()
            .pages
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
            .pages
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
        let holds = self.holds.borrow();
        for (version, hold) in holds
            .entries
            .iter()
            .filter(|(_, hold)| hold.live(&self.clock))
        {
            let mut page = PageId {
                version: version.clone(),
                number: crate::model::PageNumber(0),
            };
            let stored = hold
                .pages
                .iter()
                .filter(|number| {
                    page.number = *number;
                    state.pages.contains_key(&page)
                })
                .count();
            let bytes = stored
                .checked_mul(super::checkpoint::HELD_RECORD_BYTES)
                .ok_or(Error::Overloaded)?;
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
        let result = self
            .state_cursor()
            .pages
            .walk(Walk::Checkpoint, after, limit, |view| {
                match remaining.checked_sub(super::checkpoint::snapshot_entry_bytes(view.metadata))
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
        let replacement = Index::new(
            self.worker,
            self.metadata_capacity,
            self.availability.clone(),
            self.clock.clone(),
        );
        *replacement.retention.borrow_mut() = self.retention();
        let hash_key = self.state.borrow().pages.hash_key();
        replacement
            .state
            .borrow_mut()
            .pages
            .set_hash_key(hash_key)?;
        replacement.set_page_capacity(self.page_capacity.get())?;
        for (p, e) in snapshot.entries {
            replacement.publish(p, e)?;
        }
        for m in snapshot.metadata {
            replacement.publish_version(m)?;
        }
        // Hold and pin identities keep increasing across the replaced table,
        // so a release issued before the restore cannot match a later one.
        self.clear_holds();
        self.clear_pins();
        let last_hold = self.state.borrow().pages.last_hold_id();
        replacement
            .state
            .borrow_mut()
            .pages
            .continue_hold_ids(last_hold);
        *self.state_mut() = replacement.state.into_inner();
        // Pins are not persisted; a restored segment must not stay protected
        // with no pin owning it.
        if let Some(segments) = self.pins.borrow().segments.clone() {
            segments.clear_pinned_flags();
        }
        Ok(())
    }

    /// Drop every pin, releasing its disk holds and segment flags.
    fn clear_pins(&self) {
        let mut state = self.state_mut();
        self.pins.borrow_mut().clear(&mut state.pages);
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
            Index::validate_descriptor(m)?;
        }
        let mut pages = HashSet::default();
        let mut versions = HashSet::default();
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
impl Index {
    pub fn segment_entries_bounded(
        &self,
        segment: SegmentId,
        budget: usize,
    ) -> Vec<(PageId, RecordLocation)> {
        self.state.borrow().pages.segment(segment, budget)
    }
    pub fn segment_empty(&self, segment: SegmentId) -> bool {
        self.state.borrow().pages.segment_empty(segment)
    }
    /// Sum live payload value, not padded disk size. At most 256 mappings are
    /// inspected per segment. Larger segments use a conservative upper bound for
    /// the unseen suffix; this is a preference, never an eviction exemption.
    #[cfg(test)]
    fn segment_score(&self, segment: SegmentId) -> u64 {
        let retention = self.retention();
        self.segment_score_with(
            segment,
            &retention.scoring_at(self.clock.now(), self.disk_capacity()),
        )
    }
    #[cfg(test)]
    fn segment_score_with(
        &self,
        segment: SegmentId,
        scoring: &crate::retention::Scoring<'_>,
    ) -> u64 {
        let state = self.state.borrow();
        let size = state.pages.page_size();
        state.pages.segment_score(
            segment,
            racer_core::cache::SCAN_BUDGET,
            racer_core::cache::unseen_value_for(size.get(), scoring.any_over_share()),
            |page, metadata, heat| {
                racer_core::cache::page_value(
                    metadata.page_length_in(page, size).ok(),
                    size.get() as u32,
                    page_value(scoring, page, heat),
                )
            },
        )
    }
    #[cfg(test)]
    pub fn remove_cache(&self, cache: &racer_wire::control::CacheId) {
        self.remove_caches(&std::collections::HashSet::from([cache.clone()]));
    }
    /// Remove holds, pages, and metadata for every cache in `caches` in one
    /// pass over each table.
    pub fn remove_caches(&self, caches: &std::collections::HashSet<racer_wire::control::CacheId>) {
        if caches.is_empty() {
            return;
        }
        let mut s = self.state_mut();
        {
            let mut holds = self.holds_mut();
            let removed: Vec<_> = holds
                .entries
                .keys()
                .filter(|version| caches.contains(&version.object.cache))
                .cloned()
                .collect();
            for version in removed {
                holds.drop_version(&mut s.pages, &version);
            }
        }
        self.pins.borrow_mut().drop_caches(&mut s.pages, caches);
        s.pages.remove_caches(caches);
        s.metadata.retain(|v, _| !caches.contains(&v.object.cache));
        s.order.retain(|v| !caches.contains(&v.object.cache));
        s.current.retain(|o, _| !caches.contains(&o.cache));
    }
    fn check_length(s: &State, m: &VersionMetadata) -> Result<()> {
        if s.pages
            .version(&m.version)
            .is_some_and(|v| !v.compatible(m))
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
            s.metadata.remove(&version);
            if s.current
                .get(&version.object)
                .is_some_and(|c| c.version == version)
            {
                s.current.remove(&version.object);
            }
        }
    }
}
/// Per-worker bounded value selection, with no payload compaction.
pub struct SegmentClock {
    index: Rc<Index>,
    free_reserve: usize,
    budget: ReclaimBudget,
    segments: Rc<Segments>,
    /// Free segments reclamation keeps ready: at least `free_reserve`, raised
    /// to bridge the write demand of a checkpoint freeze. See [`Self::observe`].
    target: Cell<usize>,
    /// Free-segment low water of the checkpoint freeze in progress, if any.
    freeze: Cell<Option<FreezeWatch>>,
}

/// One observed checkpoint freeze: segment eviction and recycling stop from
/// the shard snapshot until the cut publishes, so appends can only consume
/// free segments that reclamation prepared before the freeze.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FreezeWatch {
    /// Free segments at the first observation inside the freeze.
    start: usize,
    /// Fewest free segments observed during the freeze.
    low: usize,
    /// A write found no free segment or index entry during the freeze.
    starved: bool,
}

/// Largest headroom target, as a fraction (1/N) of a worker's segments. Free
/// segments hold no cached pages, so the bound caps how much resident cache
/// adaptive headroom can displace.
pub const MAX_HEADROOM_DIVISOR: usize = 8;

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
impl Index {
    /// Whether no held record keeps `segment`.
    #[cfg(test)]
    pub(crate) fn can_reclaim(&self, segment: SegmentId) -> bool {
        !self.state.borrow().pages.segment_held(segment)
    }
    /// Whether `segment` may be evicted: no held record and no write in flight.
    #[cfg(test)]
    pub(crate) fn can_evict(&self, segment: SegmentId) -> bool {
        let state = self.state.borrow();
        state.pages.can_reclaim(segment) && !state.pages.segment_held(segment)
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
            let view = state.pages.get(&page).expect("indexed page");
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
    pub fn new(index: Rc<Index>, segments: Rc<Segments>, free_reserve: usize) -> Self {
        Self::with_budget(index, segments, free_reserve, FOREGROUND_RECLAIM_BUDGET)
    }
    pub fn with_budget(
        index: Rc<Index>,
        segments: Rc<Segments>,
        free_reserve: usize,
        budget: ReclaimBudget,
    ) -> Self {
        index.bind_hold_segments(segments.clone(), free_reserve);
        Self {
            index,
            free_reserve,
            budget,
            segments,
            target: Cell::new(free_reserve),
            freeze: Cell::new(None),
        }
    }
    /// Free segments reclamation currently keeps ready (at least the reserve).
    pub fn target(&self) -> usize {
        self.target.get()
    }
    /// Free segments right now.
    pub fn free_count(&self) -> usize {
        self.segments.free_count()
    }
    /// Track checkpoint freezes and adapt the headroom target when one ends.
    ///
    /// While a checkpoint freezes segment reuse, appends can only consume
    /// segments that were already free, so a reserve smaller than the write
    /// demand of one freeze stalls every write until publication. Each freeze
    /// records how many free segments it consumed; when it ends the target is
    /// raised to cover that demand with 50% margin above the reserve (index
    /// entries for new pages run out once free segments fall to the reserve),
    /// or doubled if writes starved. Lower demand decays the target gradually.
    pub fn observe(&self) {
        let free = self.segments.free_count();
        if self.segments.reuse_frozen() {
            let watch = self.freeze.get().unwrap_or(FreezeWatch {
                start: free,
                low: free,
                starved: false,
            });
            self.freeze.set(Some(FreezeWatch {
                low: watch.low.min(free),
                ..watch
            }));
        } else if let Some(watch) = self.freeze.take() {
            self.adapt(watch);
        }
    }
    /// A write found no free segment or index entry while reuse was frozen.
    pub fn note_starved(&self) {
        self.observe();
        if let Some(watch) = self.freeze.get() {
            self.freeze.set(Some(FreezeWatch {
                starved: true,
                ..watch
            }));
        }
    }
    fn adapt(&self, watch: FreezeWatch) {
        let current = self.target.get();
        let used = watch.start.saturating_sub(watch.low);
        let needed = if watch.starved {
            current.max(self.free_reserve + used).saturating_mul(2)
        } else {
            self.free_reserve
                .saturating_add(used)
                .saturating_add(used.div_ceil(2))
        };
        let next = if needed >= current {
            needed
        } else {
            current - (current - needed).div_ceil(4)
        };
        let ceiling = self
            .free_reserve
            .max(self.segments.count() / MAX_HEADROOM_DIVISOR);
        self.target.set(next.clamp(self.free_reserve, ceiling));
    }
    /// Rank at most 64 slots before eviction. Busy segments remain Evicting until
    /// a later poll; ownership and heat cannot prevent eventual reclamation.
    pub fn reclaim_now(&self) -> Result<()> {
        self.reclaim_at(self.index.clock.now())
    }
    /// [`Self::reclaim_now`] with retention heat evaluated at an explicit time.
    pub fn reclaim_at(&self, now: std::time::Instant) -> Result<()> {
        self.observe();
        self.reclaim_to(now, self.target.get())
    }
    /// Free index entries when the index is full: evict at least one more
    /// segment than is free or evicting now, chosen by the same score as
    /// space reclaim (lowest value first, over-share caches first).
    /// When nothing sealed can be evicted, the open tail is sealed and
    /// reclaimed instead (its unused bytes are recycled with it).
    pub fn reclaim_entries(&self) -> Result<()> {
        let before = self.index.state.borrow().pages.len();
        let result = self.reclaim_one();
        if self.index.state.borrow().pages.len() < before || !self.segments.seal_open() {
            return result;
        }
        self.reclaim_one()
    }
    fn reclaim_one(&self) -> Result<()> {
        let segments = &self.segments;
        self.observe();
        let target = segments.free_count() + segments.evicting_count() + 1;
        self.reclaim_to(self.index.clock.now(), target.max(self.target.get()))
    }
    fn reclaim_to(&self, now: std::time::Instant, free_reserve: usize) -> Result<()> {
        let retention = self.index.retention();
        let scoring = retention.scoring_at(now, self.index.disk_capacity());
        let size = self.index.state.borrow().pages.page_size();
        let unseen = racer_core::cache::unseen_value_for(size.get(), scoring.any_over_share());
        let mut evicted = Vec::new();
        let result = self.index.state_mut().pages.reclaim(
            &self.segments,
            page_alloc::disk_index::ReclaimBudget {
                free_reserve,
                max_visits: self.budget.segment_visits,
                max_entries: self.budget.mapping_removals,
            },
            racer_core::cache::SCAN_BUDGET,
            unseen,
            |page, metadata, heat| {
                racer_core::cache::page_value(
                    metadata.page_length_in(page, size).ok(),
                    size.get() as u32,
                    page_value(&scoring, page, heat),
                )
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::CacheKey;
    use crate::model::StrongEtag;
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
            Rc::new(Index::new(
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

    fn clock_over(segments: Rc<Segments>, reserve: usize) -> SegmentClock {
        let env = racer_io::Env::host();
        SegmentClock::new(Rc::new(index(&env, 64)), segments, reserve)
    }

    /// Fill `n` free segments with one sealed record each.
    fn consume(segments: &Segments, n: usize) {
        for _ in 0..n {
            drop(segments.append(512).unwrap());
        }
    }

    #[test]
    fn headroom_grows_to_cover_freeze_demand() {
        let segments = Rc::new(segments(512, 64));
        let clock = clock_over(segments.clone(), 2);
        assert_eq!(clock.target(), 2);
        let frozen = segments.freeze().unwrap();
        frozen.thaw_appends();
        clock.observe();
        consume(&segments, 4);
        clock.observe();
        // Still frozen: nothing adapts yet.
        assert_eq!(clock.target(), 2);
        drop(frozen);
        clock.observe();
        // Reserve 2 plus 4 consumed plus 50% margin.
        assert_eq!(clock.target(), 8);
        // Reclamation now keeps the raised headroom free.
        let _ = clock.reclaim_now();
        assert!(segments.free_count() >= 8);
    }

    #[test]
    fn headroom_doubles_on_starvation_and_is_capped() {
        let segments = Rc::new(segments(512, 64));
        let clock = clock_over(segments.clone(), 2);
        for expected in [4, 8, 8] {
            let frozen = segments.freeze().unwrap();
            clock.note_starved();
            drop(frozen);
            clock.observe();
            // 64 segments cap the headroom at 64 / 8 = 8.
            assert_eq!(clock.target(), expected);
        }
    }

    #[test]
    fn headroom_decays_gradually_but_not_below_reserve() {
        let segments = Rc::new(segments(512, 64));
        let clock = clock_over(segments.clone(), 2);
        let frozen = segments.freeze().unwrap();
        clock.note_starved();
        drop(frozen);
        clock.observe();
        assert_eq!(clock.target(), 4);
        let mut previous = clock.target();
        for _ in 0..8 {
            let frozen = segments.freeze().unwrap();
            clock.observe();
            drop(frozen);
            clock.observe();
            assert!(clock.target() <= previous);
            assert!(clock.target() >= 2);
            previous = clock.target();
        }
        assert_eq!(clock.target(), 2);
    }

    #[test]
    fn headroom_ignores_observations_without_freeze() {
        let segments = Rc::new(segments(512, 64));
        let clock = clock_over(segments.clone(), 3);
        consume(&segments, 10);
        clock.observe();
        clock.note_starved();
        assert_eq!(clock.target(), 3);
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
    fn index(env: &racer_io::Env, capacity: usize) -> Index {
        Index::new(
            WorkerId(0),
            capacity,
            crate::test_support::availability(env),
            env.ctx.clock.clone(),
        )
    }
    #[test]
    fn reclaim_prepares_one_scoring_pass() {
        let env = racer_io::Env::host();
        let index = Rc::new(index(&env, 8));
        index.set_page_capacity(4).unwrap();
        let segments = Rc::new(segments(1024, 2));
        for i in 0..2 {
            drop(segments.append(1024).unwrap());
            for j in 0..2 {
                let (page, entry) = indexed(descriptor(&format!("{i}-{j}"), 17), i);
                index.publish(page, entry).unwrap();
            }
        }
        let calls = Rc::new(Cell::new(0));
        index.retention().set_ownership_pass(Rc::new({
            let calls = calls.clone();
            move || {
                calls.set(calls.get() + 1);
                Rc::new(|_| true)
            }
        }));
        let clock = SegmentClock::new(index.clone(), segments, 1);
        clock.reclaim_now().unwrap();
        assert_eq!(calls.get(), 1);
        assert_eq!(index.snapshot().unwrap().entries.len(), 2);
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
        index.state.borrow().pages.check();
        // A location other than the appended one is refused and releases the ticket.
        let mut ticket = index.reserve_page_for(&page).unwrap();
        let (lease, location) = ticket.append(&page, &segments, 512).unwrap();
        drop(lease);
        let mut wrong = location.clone();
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
                    location: location.clone(),
                    ..entry
                },
            )
            .unwrap();
        assert_eq!(index.lookup(&page).unwrap().unwrap().location, location);
        assert!(index.can_evict(location.segment));
        index.state.borrow().pages.check();
    }
    #[test]
    fn hard_hold_capacity_dedup_extension_release_and_eviction() {
        let env = racer_io::Env::host();
        let segments = Rc::new(segments(1024, 6));
        let index = Rc::new(index(&env, 8));
        index.set_page_capacity(6).unwrap();
        let clock = SegmentClock::new(index.clone(), segments.clone(), 1);
        let (page, entry) = indexed(descriptor("held", 17), 0);
        drop(segments.append(1024).unwrap());
        index.publish(page.clone(), entry).unwrap();
        let until = racer_io::Clock::host().wall_now() + std::time::Duration::from_secs(60);
        index.reserve_hold(&page.version, 2, until).unwrap();
        index.reserve_hold(&page.version, 2, until).unwrap();
        index
            .extend_hold(&page.version, until - std::time::Duration::from_secs(1))
            .unwrap();
        assert_eq!(index.hold_expiry(&page.version), Some(until));
        assert!(!index.can_evict(SegmentId(0)));
        assert_eq!(index.remove_bounded(SegmentId(0), 1), 0);
        assert!(!index.can_evict(SegmentId(0)));
        let other = descriptor("other", 17).version;
        assert_eq!(index.reserve_hold(&other, 2, until), Err(Error::Overloaded));
        index.release_hold(&page.version).unwrap();
        index.reserve_hold(&other, 2, until).unwrap();
        assert!(index.is_held(&page));
        for _ in 0..5 {
            drop(segments.append(1024).unwrap());
        }
        assert_eq!(segments.free_count(), 0);
        clock.reclaim_now().unwrap();
        assert!(index.lookup(&page).unwrap().is_some());
        assert_eq!(
            segments.state(SegmentId(0)),
            Ok(page_alloc::SegmentState::Sealed)
        );
        index.release_hold(&other).unwrap();
        assert_eq!(index.hold_expiry(&other), None);
        assert_eq!(
            index.reserve_hold(&other, usize::MAX, until),
            Err(Error::Overloaded)
        );
    }

    fn page_set(numbers: &[u64]) -> super::super::holds::HoldPages {
        numbers
            .iter()
            .copied()
            .map(crate::model::PageNumber)
            .collect()
    }

    /// Pins have their own cap and do not consume spill-hold capacity.
    #[test]
    fn pins_bypass_the_hold_percentage() {
        use super::super::pins::FillId;
        let env = racer_io::Env::host();
        let segments = Rc::new(segments(1024, 8));
        let index = Rc::new(index(&env, 8));
        index.set_page_capacity(8).unwrap();
        let _clock = SegmentClock::new(index.clone(), segments.clone(), 1);
        index.set_hold_capacity_percent(1).unwrap();
        let version = descriptor("pin", 17).version;
        let at = |number| PageId {
            version: version.clone(),
            number: crate::model::PageNumber(number),
        };
        let until = racer_io::Clock::host().wall_now() + std::time::Duration::from_secs(60);
        // Zero disables pins outright.
        index.set_pin_capacity_percent(0).unwrap();
        assert_eq!(
            index.reserve_pin_pages(FillId(1), &version, &page_set(&[0]), until),
            Err(Error::Overloaded)
        );
        index.set_pin_capacity_percent(100).unwrap();
        // The hold cap rounds to zero segments, but pins still admit pages.
        assert_eq!(
            index.reserve_hold(&version, 1, until),
            Err(Error::Overloaded)
        );
        let epoch = index
            .reserve_pin_pages(FillId(1), &version, &page_set(&[0, 1]), until)
            .unwrap();
        assert!(index.is_pinned(&at(0)));
        assert!(index.is_held(&at(0)));
        assert_eq!(index.held_page_expiry(&at(0)), None, "not stored yet");
        let other = descriptor("other", 17).version;
        let other_epoch = index
            .reserve_pin_pages(FillId(2), &other, &page_set(&[0]), until)
            .unwrap();
        index.release_pin_pages(FillId(1), &version, &page_set(&[0]), epoch);
        assert!(!index.is_pinned(&at(0)));
        assert!(index.is_pinned(&at(1)));
        index.release_pin_pages(FillId(1), &version, &page_set(&[1]), epoch);
        assert!(!index.is_pinned(&at(1)));
        let other_page = PageId {
            version: other.clone(),
            number: crate::model::PageNumber(0),
        };
        index.release_pin_pages(FillId(2), &other, &page_set(&[0]), other_epoch);
        assert!(!index.is_pinned(&other_page));
    }

    /// A pinned write lands in a pinned segment, survives reclaim while the
    /// pin lives, and becomes evictable after release.
    #[test]
    fn pinned_write_uses_pinned_segment_and_release_makes_it_evictable() {
        use super::super::pins::FillId;
        let env = racer_io::Env::host();
        let segments = Rc::new(segments(1024, 2));
        let index = Rc::new(index(&env, 4));
        index.set_page_capacity(2).unwrap();
        index.set_pin_capacity_percent(100).unwrap();
        let _clock = SegmentClock::new(index.clone(), segments.clone(), 1);
        let (page, entry) = indexed(descriptor("pinned", 17), 0);
        let version = page.version.clone();
        let until = racer_io::Clock::host().wall_now() + std::time::Duration::from_secs(60);
        let epoch = index
            .reserve_pin_pages(FillId(1), &version, &page_set(&[0]), until)
            .unwrap();
        let mut ticket = index.reserve_page_for(&page).unwrap();
        assert!(ticket.pinned);
        let (lease, location) = ticket.append(&page, &segments, 512).unwrap();
        // The pending append holds the segment until it publishes.
        assert!(segments.pinned(location.segment).unwrap());
        ticket
            .publish(
                page.clone(),
                IndexedPage {
                    location: location.clone(),
                    ..entry
                },
            )
            .unwrap();
        drop(lease);
        assert!(segments.pinned(location.segment).unwrap());
        assert!(index.is_pinned(&page));
        assert_eq!(index.held_page_expiry(&page), Some(until));
        assert!(!index.can_evict(location.segment));
        // Seal the pinned tail and fill the other segment so reclaim must act.
        assert!(segments.seal_pinned_open());
        drop(segments.append(1024).unwrap());
        SegmentClock::new(index.clone(), segments.clone(), 1)
            .reclaim_now()
            .unwrap();
        assert!(
            index.lookup(&page).unwrap().is_some(),
            "a pinned segment is not reclaimed"
        );
        index.release_pin_pages(FillId(1), &version, &page_set(&[0]), epoch);
        assert!(!index.is_pinned(&page));
        assert!(!segments.pinned(location.segment).unwrap());
        assert!(index.can_evict(location.segment));
        SegmentClock::new(index.clone(), segments.clone(), 2)
            .reclaim_now()
            .unwrap();
        assert!(index.lookup(&page).unwrap().is_none());
    }

    /// Pinning a resident page charges its ordinary segment against the pin
    /// budget immediately and releases it with the last holder.
    #[test]
    fn resident_pin_charges_its_segment() {
        use super::super::pins::FillId;
        let env = racer_io::Env::host();
        let segments = Rc::new(segments(1024, 4));
        let index = Rc::new(index(&env, 8));
        index.set_page_capacity(4).unwrap();
        index.set_pin_capacity_percent(100).unwrap();
        let _clock = SegmentClock::new(index.clone(), segments.clone(), 1);
        let (page, entry) = indexed(descriptor("warm", 17), 0);
        let segment = entry.location.segment;
        drop(segments.append(1024).unwrap());
        index.publish(page.clone(), entry).unwrap();
        assert!(!segments.pinned(segment).unwrap());
        let until = racer_io::Clock::host().wall_now() + std::time::Duration::from_secs(60);
        let epoch = index
            .reserve_pin_pages(FillId(1), &page.version, &page_set(&[0]), until)
            .unwrap();
        assert!(segments.pinned(segment).unwrap());
        assert_eq!(segments.pinned_count(), 1);
        assert!(!index.can_evict(segment));
        index.release_pin_pages(FillId(1), &page.version, &page_set(&[0]), epoch);
        assert!(!segments.pinned(segment).unwrap());
        assert_eq!(segments.pinned_count(), 0);
        assert!(index.can_evict(segment));
    }

    /// A checkpoint freeze refuses the clear of the last pin's segment. The
    /// release must stay pending and keep charging the segment until the
    /// maintenance sweep retries after the thaw.
    #[test]
    fn last_pin_release_stays_charged_until_the_freeze_ends() {
        use super::super::pins::FillId;
        let env = racer_io::Env::host();
        let segments = Rc::new(segments(1024, 4));
        let index = Rc::new(index(&env, 8));
        index.set_page_capacity(4).unwrap();
        index.set_pin_capacity_percent(100).unwrap();
        let _clock = SegmentClock::new(index.clone(), segments.clone(), 1);
        let (page, entry) = indexed(descriptor("frozen", 17), 0);
        let segment = entry.location.segment;
        drop(segments.append(1024).unwrap());
        index.publish(page.clone(), entry).unwrap();
        let until = racer_io::Clock::host().wall_now() + std::time::Duration::from_secs(60);
        let epoch = index
            .reserve_pin_pages(FillId(1), &page.version, &page_set(&[0]), until)
            .unwrap();
        assert!(segments.pinned(segment).unwrap());
        // Releasing during the freeze cannot clear the flag.
        let freeze = segments.freeze().unwrap();
        index.release_pin_pages(FillId(1), &page.version, &page_set(&[0]), epoch);
        assert!(!index.is_pinned(&page));
        assert!(segments.pinned(segment).unwrap());
        assert_eq!(
            segments.pinned_count(),
            1,
            "still charged against the budget"
        );
        // A maintenance turn during the freeze must not lose the release.
        let generation = index.generation();
        index.expire_pins(usize::MAX);
        assert_eq!(
            index.generation(),
            generation,
            "a frozen retry does not mutate"
        );
        assert!(segments.pinned(segment).unwrap());
        assert_eq!(segments.pinned_count(), 1);
        assert!(index.pins.borrow().deferred.contains(&segment));
        drop(freeze);
        // With no pin entries left, the sweep still retries the pending clear.
        index.expire_pins(usize::MAX);
        assert_ne!(index.generation(), generation, "thaw clears the segment");
        assert!(!segments.pinned(segment).unwrap());
        assert_eq!(segments.pinned_count(), 0);
        assert!(index.pins.borrow().deferred.is_empty());
        assert!(index.can_evict(segment));
    }

    /// Pin membership cannot exceed its percentage of the page index, even
    /// when every page is only reserved and not yet stored.
    #[test]
    fn pin_membership_respects_the_page_index_percentage() {
        use super::super::pins::FillId;
        let env = racer_io::Env::host();
        let segments = Rc::new(segments(1024, 8));
        let index = Rc::new(index(&env, 8));
        index.set_page_capacity(4).unwrap();
        index.set_pin_capacity_percent(50).unwrap();
        let _clock = SegmentClock::new(index.clone(), segments, 1);
        let version = descriptor("pin", 17).version;
        let until = racer_io::Clock::host().wall_now() + std::time::Duration::from_secs(60);
        // Half of four page slots admits two members.
        let first = index
            .reserve_pin_pages(FillId(1), &version, &page_set(&[0]), until)
            .unwrap();
        let second = index
            .reserve_pin_pages(FillId(1), &version, &page_set(&[1]), until)
            .unwrap();
        assert_eq!(
            index.reserve_pin_pages(FillId(1), &version, &page_set(&[2]), until),
            Err(Error::Overloaded)
        );
        index.release_pin_pages(FillId(1), &version, &page_set(&[0]), first);
        index.release_pin_pages(FillId(1), &version, &page_set(&[1]), second);
        // Room returns when the budget is released.
        index
            .reserve_pin_pages(FillId(1), &version, &page_set(&[2]), until)
            .unwrap();
    }

    /// At the pinned segment cap, a reservation that needs another segment is
    /// rejected, while a renewal that adds none still succeeds.
    #[test]
    fn pin_admission_reserves_segment_headroom() {
        use super::super::pins::FillId;
        let env = racer_io::Env::host();
        let segments = Rc::new(segments(1024, 4));
        let index = Rc::new(index(&env, 8));
        index.set_page_capacity(8).unwrap();
        index.set_pin_capacity_percent(50).unwrap();
        let _clock = SegmentClock::new(index.clone(), segments.clone(), 1);
        let until = racer_io::Clock::host().wall_now() + std::time::Duration::from_secs(60);
        let (a, a_entry) = indexed(descriptor("a", 17), 0);
        let (b, b_entry) = indexed(descriptor("b", 17), 1);
        drop(segments.append(1024).unwrap());
        drop(segments.append(1024).unwrap());
        index.publish(a.clone(), a_entry).unwrap();
        index.publish(b.clone(), b_entry).unwrap();
        // Two of four segments is the configured cap.
        let a_epoch = index
            .reserve_pin_pages(FillId(1), &a.version, &page_set(&[0]), until)
            .unwrap();
        let b_epoch = index
            .reserve_pin_pages(FillId(2), &b.version, &page_set(&[0]), until)
            .unwrap();
        assert_eq!(segments.pinned_count(), 2);
        let missing = descriptor("missing", 17).version;
        assert_eq!(
            index.reserve_pin_pages(FillId(3), &missing, &page_set(&[0]), until),
            Err(Error::Overloaded)
        );
        // Renewals need no new segment and still fit at the cap.
        index.renew_pin(FillId(1), &a.version, until).unwrap();
        index.release_pin_pages(FillId(1), &a.version, &page_set(&[0]), a_epoch);
        assert_eq!(segments.pinned_count(), 1);
        index
            .reserve_pin_pages(FillId(3), &missing, &page_set(&[0]), until)
            .unwrap();
        index.release_pin_pages(FillId(2), &b.version, &page_set(&[0]), b_epoch);
    }

    #[test]
    fn pin_budget_counts_each_missing_page_and_pending_reservation() {
        use super::super::pins::FillId;
        let env = racer_io::Env::host();
        let segments = Rc::new(segments(1024, 4));
        let index = Rc::new(index(&env, 16));
        index.set_page_capacity(16).unwrap();
        let _clock = SegmentClock::new(index.clone(), segments.clone(), 1);
        let version = descriptor("pending", 17).version;
        let until = index.clock().wall_now() + std::time::Duration::from_secs(60);
        assert_eq!(
            index.reserve_pin_pages(FillId(1), &version, &page_set(&[0, 1, 2]), until),
            Err(Error::Overloaded)
        );
        let first = index
            .reserve_pin_pages(FillId(1), &version, &page_set(&[0]), until)
            .unwrap();
        index
            .reserve_pin_pages(FillId(2), &version, &page_set(&[1]), until)
            .unwrap();
        assert_eq!(segments.pinned_count(), 0);
        assert_eq!(
            index.reserve_pin_pages(FillId(3), &version, &page_set(&[2]), until),
            Err(Error::Overloaded)
        );
        // Another fill sharing a pending page needs no additional segment.
        index
            .reserve_pin_pages(FillId(3), &version, &page_set(&[0]), until)
            .unwrap();
        index.release_pin_pages(FillId(1), &version, &page_set(&[0]), first);
        assert_eq!(
            index.reserve_pin_pages(FillId(4), &version, &page_set(&[2]), until),
            Err(Error::Overloaded)
        );
    }

    /// Membership bookkeeping is proportional to the request, not the fill's
    /// accumulated pages. This counter excludes the separate budget walks.
    #[test]
    fn pagewise_pin_membership_visits_only_requested_pages() {
        use super::super::pins::FillId;
        for count in [64usize, 128] {
            let env = racer_io::Env::host();
            let segments = Rc::new(segments(1024, count + 1));
            let index = Rc::new(index(&env, count * 2));
            index.set_page_capacity(count * 2).unwrap();
            index.set_pin_capacity_percent(100).unwrap();
            let _clock = SegmentClock::new(index.clone(), segments, 1);
            let version = descriptor("pagewise", 17).version;
            let until = index.clock().wall_now() + std::time::Duration::from_secs(60);
            let key = (FillId(1), version.clone());
            for number in 0..count as u64 {
                index
                    .reserve_pin_pages(FillId(1), &version, &page_set(&[number]), until)
                    .unwrap();
            }
            assert_eq!(index.pin_member_visits.get(), count);
            {
                let pins = index.pins.borrow();
                let pin = &pins.entries[&key];
                assert_eq!(pin.pages.len(), count);
                assert_eq!(pin.holders.len(), count);
                assert_eq!(pin.ids.len(), count);
                assert_eq!(pins.members, count);
                assert!(pin.holders.values().all(|holder| holder.count == 1));
            }
            // Repeating one member adds a reader but no membership or hold.
            index
                .reserve_pin_pages(FillId(1), &version, &page_set(&[0]), until)
                .unwrap();
            assert_eq!(index.pin_member_visits.get(), count + 1);
            let later = until + std::time::Duration::from_secs(1);
            index
                .reserve_pin_pages(FillId(1), &version, &page_set(&[]), later)
                .unwrap();
            assert_eq!(index.pin_member_visits.get(), count + 1);
            // Failure of a mixed old/new request must leave both untouched.
            assert_eq!(
                index.reserve_pin_pages(FillId(1), &version, &page_set(&[0, count as u64]), later),
                Err(Error::Overloaded)
            );
            assert_eq!(index.pin_member_visits.get(), count + 3);
            let pins = index.pins.borrow();
            let pin = &pins.entries[&key];
            assert_eq!(pin.pages.len(), count);
            assert_eq!(pin.ids.len(), count);
            assert_eq!(pin.holders[&crate::model::PageNumber(0)].count, 2);
            assert!(!pin.pages.contains(&crate::model::PageNumber(count as u64)));
            assert_eq!(pin.until, later);
            assert_eq!(pins.members, count);
        }
    }

    #[test]
    fn invalidated_shared_pin_can_refill_at_its_segment_cap() {
        use super::super::pins::FillId;
        for frozen in [false, true] {
            let env = racer_io::Env::host();
            let segments = Rc::new(segments(1024, 2));
            let index = Rc::new(index(&env, 4));
            index.set_page_capacity(4).unwrap();
            index.set_hold_capacity_percent(100).unwrap();
            let _clock = SegmentClock::new(index.clone(), segments.clone(), 1);
            let (page, entry) = indexed(descriptor("invalidated-pin", 17), 0);
            let until = index.clock().wall_now() + std::time::Duration::from_secs(60);
            let first = index
                .reserve_pin_pages(FillId(1), &page.version, &page_set(&[0]), until)
                .unwrap();
            let second = index
                .reserve_pin_pages(FillId(2), &page.version, &page_set(&[0]), until)
                .unwrap();
            let spill = index
                .reserve_hold_pages(&page.version, &page_set(&[0]), until)
                .unwrap();
            let mut ticket = index.reserve_page_for(&page).unwrap();
            let (lease, old) = ticket.append(&page, &segments, 1024).unwrap();
            ticket
                .publish(
                    page.clone(),
                    IndexedPage {
                        location: old.clone(),
                        ..entry.clone()
                    },
                )
                .unwrap();
            drop(lease);
            let mut stale = old.clone();
            stale.generation = Generation(stale.generation.0 + 1);
            index.remove_if_matches(&page, &stale);
            assert!(index.lookup(&page).unwrap().is_some());
            assert_eq!(segments.pinned_count(), 1);
            let guard = frozen.then(|| segments.freeze().unwrap());
            index.remove_if_matches(&page, &old);
            assert!(index.lookup(&page).unwrap().is_none());
            assert!(index.is_pinned(&page));
            {
                let pins = index.pins.borrow();
                for fill in [FillId(1), FillId(2)] {
                    assert_eq!(
                        pins.entries[&(fill, page.version.clone())].holders[&page.number].counted,
                        None
                    );
                }
                assert_eq!(pins.deferred.contains(&old.segment), frozen);
            }
            assert_eq!(segments.pinned_count(), usize::from(frozen));
            drop(guard);
            index.expire_pins(16);
            assert_eq!(segments.pinned_count(), 0);
            let mut ticket = index.reserve_page_for(&page).unwrap();
            let (lease, replacement) = ticket.append(&page, &segments, 1024).unwrap();
            ticket
                .publish(
                    page.clone(),
                    IndexedPage {
                        location: replacement.clone(),
                        ..entry
                    },
                )
                .unwrap();
            drop(lease);
            assert_ne!(replacement.segment, old.segment);
            index.remove_if_matches(&page, &old);
            assert_eq!(index.lookup(&page).unwrap().unwrap().location, replacement);
            index.release_pin_pages(FillId(1), &page.version, &page_set(&[0]), first);
            assert_eq!(segments.pinned_count(), 1);
            index.release_pin_pages(FillId(2), &page.version, &page_set(&[0]), second);
            assert_eq!(segments.pinned_count(), 0);
            assert!(
                !index.can_evict(replacement.segment),
                "spill hold still owns it"
            );
            index.release_hold_pages(&page.version, &page_set(&[0]), spill);
            assert!(index.can_evict(replacement.segment));
        }
    }

    #[test]
    fn pins_and_spill_holds_share_a_joint_segment_cap() {
        use super::super::pins::FillId;
        for pins_first in [false, true] {
            let env = racer_io::Env::host();
            let segments = Rc::new(segments(1024, 4));
            let index = Rc::new(index(&env, 16));
            index.set_page_capacity(16).unwrap();
            let _clock = SegmentClock::new(index.clone(), segments, 1);
            let version = descriptor("joint", 17).version;
            let until = index.clock().wall_now() + std::time::Duration::from_secs(60);
            if pins_first {
                index
                    .reserve_pin_pages(FillId(1), &version, &page_set(&[0, 1]), until)
                    .unwrap();
                assert_eq!(
                    index.reserve_hold_pages(&version, &page_set(&[2, 3]), until),
                    Err(Error::Overloaded)
                );
                index
                    .reserve_hold_pages(&version, &page_set(&[2]), until)
                    .unwrap();
            } else {
                index
                    .reserve_hold_pages(&version, &page_set(&[0, 1]), until)
                    .unwrap();
                assert_eq!(
                    index.reserve_pin_pages(FillId(1), &version, &page_set(&[2, 3]), until),
                    Err(Error::Overloaded)
                );
                index
                    .reserve_pin_pages(FillId(1), &version, &page_set(&[2]), until)
                    .unwrap();
            }
            // Sharing an already promised page does not consume the reserve.
            if pins_first {
                index
                    .reserve_hold_pages(&version, &page_set(&[0]), until)
                    .unwrap();
            } else {
                index
                    .reserve_pin_pages(FillId(1), &version, &page_set(&[0]), until)
                    .unwrap();
            }
        }
    }

    #[test]
    fn shared_pending_pages_do_not_charge_index_capacity_twice() {
        use super::super::pins::FillId;
        let env = racer_io::Env::host();
        let segments = Rc::new(segments(1024, 4));
        let index = Rc::new(index(&env, 16));
        index.set_page_capacity(2).unwrap();
        index.set_pin_capacity_percent(100).unwrap();
        index.set_hold_capacity_percent(100).unwrap();
        let _clock = SegmentClock::new(index.clone(), segments, 1);
        let version = descriptor("shared-pending", 17).version;
        let until = index.clock().wall_now() + std::time::Duration::from_secs(60);
        index
            .reserve_pin_pages(FillId(1), &version, &page_set(&[0, 1]), until)
            .unwrap();
        index
            .reserve_hold_pages(&version, &page_set(&[0, 1]), until)
            .unwrap();
        index
            .reserve_pin_pages(FillId(1), &version, &page_set(&[0, 1]), until)
            .unwrap();
        assert_eq!(index.hold_unused(), 2);
    }

    #[test]
    fn pin_reservation_reclaims_a_warm_full_index_without_evicting_holds() {
        use super::super::pins::FillId;
        let env = racer_io::Env::host();
        let segments = Rc::new(segments(1024, 4));
        let index = Rc::new(index(&env, 16));
        index.set_page_capacity(2).unwrap();
        let _clock = SegmentClock::new(index.clone(), segments.clone(), 1);
        let (held, held_entry) = indexed(descriptor("held", 17), 0);
        let (warm, warm_entry) = indexed(descriptor("warm", 17), 1);
        drop(segments.append(1024).unwrap());
        drop(segments.append(1024).unwrap());
        index.publish(held.clone(), held_entry).unwrap();
        index.publish(warm.clone(), warm_entry).unwrap();
        let until = index.clock().wall_now() + std::time::Duration::from_secs(60);
        index
            .reserve_hold_pages(&held.version, &page_set(&[0]), until)
            .unwrap();
        let (page, entry) = indexed(descriptor("fill", 17), 0);
        index
            .reserve_pin_pages(FillId(1), &page.version, &page_set(&[0]), until)
            .unwrap();
        assert!(index.lookup(&held).unwrap().is_some());
        assert!(index.lookup(&warm).unwrap().is_none());
        let mut ticket = index.reserve_page_for(&page).unwrap();
        let (lease, location) = ticket.append(&page, &segments, 1024).unwrap();
        ticket
            .publish(page.clone(), IndexedPage { location, ..entry })
            .unwrap();
        drop(lease);
        assert!(index.lookup(&page).unwrap().is_some());
        assert!(index.is_pinned(&page));
        assert_eq!(index.state.borrow().pages.len(), 2);
    }

    #[test]
    fn pin_budget_rejection_does_not_reclaim_a_full_index() {
        use super::super::pins::FillId;
        let env = racer_io::Env::host();
        let segments = Rc::new(segments(1024, 4));
        let index = Rc::new(index(&env, 16));
        index.set_page_capacity(1).unwrap();
        index.set_pin_capacity_percent(0).unwrap();
        let _clock = SegmentClock::new(index.clone(), segments.clone(), 1);
        let (warm, entry) = indexed(descriptor("warm", 17), 0);
        drop(segments.append(1024).unwrap());
        index.publish(warm.clone(), entry).unwrap();
        let until = index.clock().wall_now() + std::time::Duration::from_secs(60);
        let version = descriptor("refused", 17).version;
        let before = segments.snapshot();
        assert_eq!(
            index.reserve_pin_pages(FillId(1), &version, &page_set(&[0]), until),
            Err(Error::Overloaded)
        );
        assert_eq!(segments.snapshot(), before);
        assert!(index.lookup(&warm).unwrap().is_some());
    }

    #[test]
    fn unreclaimable_index_pressure_is_not_a_pin_budget_rejection() {
        use super::super::pins::FillId;
        let env = racer_io::Env::host();
        let segments = Rc::new(segments(1024, 8));
        let index = Rc::new(index(&env, 16));
        index.set_page_capacity(2).unwrap();
        index.set_hold_capacity_percent(100).unwrap();
        index.set_pin_capacity_percent(100).unwrap();
        let _clock = SegmentClock::new(index.clone(), segments.clone(), 1);
        let (first, first_entry) = indexed(descriptor("first", 17), 0);
        let (second, second_entry) = indexed(descriptor("second", 17), 1);
        drop(segments.append(1024).unwrap());
        drop(segments.append(1024).unwrap());
        index.publish(first.clone(), first_entry).unwrap();
        index.publish(second.clone(), second_entry).unwrap();
        let until = index.clock().wall_now() + std::time::Duration::from_secs(60);
        let first_epoch = index
            .reserve_hold_pages(&first.version, &page_set(&[0]), until)
            .unwrap();
        index
            .reserve_hold_pages(&second.version, &page_set(&[0]), until)
            .unwrap();
        let version = descriptor("fill", 17).version;
        assert_eq!(
            index.reserve_pin_pages(FillId(1), &version, &page_set(&[0]), until),
            Err(Error::Unavailable)
        );
        assert!(index.lookup(&first).unwrap().is_some());
        assert!(index.lookup(&second).unwrap().is_some());
        assert!(index.pins.borrow().entries.is_empty());
        index.release_hold_pages(&first.version, &page_set(&[0]), first_epoch);
        index
            .reserve_pin_pages(FillId(1), &version, &page_set(&[0]), until)
            .unwrap();
        assert!(index.lookup(&first).unwrap().is_none());
        assert!(index.lookup(&second).unwrap().is_some());
    }

    /// A page shared by several fills and versions stays pinned until the last
    /// live reservation releases it, and the reverse index follows every
    /// release.
    #[test]
    fn pin_index_tracks_shared_pages_across_fills_and_versions() {
        use super::super::pins::FillId;
        let env = racer_io::Env::host();
        let segments = Rc::new(segments(1024, 8));
        let index = Rc::new(index(&env, 16));
        index.set_page_capacity(16).unwrap();
        index.set_pin_capacity_percent(100).unwrap();
        let _clock = SegmentClock::new(index.clone(), segments, 1);
        let first = descriptor("shared", 17).version;
        let second = descriptor("other", 17).version;
        let at = |version: &ObjectVersion, number| PageId {
            version: version.clone(),
            number: crate::model::PageNumber(number),
        };
        let now = racer_io::Clock::host().wall_now();
        let early = now + std::time::Duration::from_secs(30);
        let late = now + std::time::Duration::from_secs(60);
        let first_epoch = index
            .reserve_pin_pages(FillId(1), &first, &page_set(&[0, 1]), early)
            .unwrap();
        let second_epoch = index
            .reserve_pin_pages(FillId(2), &first, &page_set(&[0]), late)
            .unwrap();
        let other_epoch = index
            .reserve_pin_pages(FillId(3), &second, &page_set(&[0]), early)
            .unwrap();
        assert!(index.is_pinned(&at(&first, 0)));
        assert!(index.is_pinned(&at(&first, 1)));
        assert!(index.is_pinned(&at(&second, 0)));
        // The shared page reports the later of its two live deadlines.
        assert_eq!(index.pin_expiry(&at(&first, 0)), Some(late));
        assert_eq!(index.pin_expiry(&at(&first, 1)), Some(early));
        assert_eq!(index.pin_expiry(&at(&second, 0)), Some(early));
        // Releasing one holder leaves the shared page pinned by the other.
        index.release_pin_pages(FillId(2), &first, &page_set(&[0]), second_epoch);
        assert!(index.is_pinned(&at(&first, 0)));
        assert_eq!(index.pin_expiry(&at(&first, 0)), Some(early));
        index.release_pin_pages(FillId(1), &first, &page_set(&[0]), first_epoch);
        assert!(!index.is_pinned(&at(&first, 0)));
        assert!(index.is_pinned(&at(&first, 1)));
        index.release_pin_pages(FillId(1), &first, &page_set(&[1]), first_epoch);
        assert!(!index.is_pinned(&at(&first, 1)));
        // A different version never inherits the first version's holders.
        assert!(index.is_pinned(&at(&second, 0)));
        index.release_pin_pages(FillId(3), &second, &page_set(&[0]), other_epoch);
        assert!(!index.is_pinned(&at(&second, 0)));
        let pins = index.pins.borrow();
        assert!(pins.entries.is_empty());
        assert!(pins.page_fills.is_empty(), "reverse index fully released");
    }

    /// An expired but unswept pin stops reporting as pinned, does not take a
    /// new store into its segment accounting, and leaves the reverse index
    /// when the maintenance sweep removes it.
    #[test]
    fn pin_index_filters_expired_entries_and_new_stores() {
        use super::super::pins::FillId;
        let clock = racer_io::SimClock::new(31);
        let sim_env = clock.ctx(0);
        let env = racer_io::Env::new(racer_io::Driver::Uring, sim_env.clone());
        let sim_ctx = sim_env.clone();
        let segments = Rc::new(segments(1024, 4));
        let index = Rc::new(index(&env, 8));
        index.set_page_capacity(8).unwrap();
        index.set_pin_capacity_percent(100).unwrap();
        let _clock = SegmentClock::new(index.clone(), segments.clone(), 1);
        let (page, entry) = indexed(descriptor("expiring", 17), 0);
        let version = page.version.clone();
        drop(segments.append(1024).unwrap());
        let now = sim_ctx.clock.wall_now();
        let live = now + std::time::Duration::from_secs(60);
        let dead = now + std::time::Duration::from_secs(10);
        index
            .reserve_pin_pages(FillId(1), &version, &page_set(&[0]), live)
            .unwrap();
        index
            .reserve_pin_pages(FillId(2), &version, &page_set(&[0]), dead)
            .unwrap();
        clock.advance(std::time::Duration::from_secs(11));
        assert!(index.is_pinned(&page));
        assert_eq!(index.pin_expiry(&page), Some(live));
        // Only the live fill charges the stored page to the new segment.
        index.publish(page.clone(), entry).unwrap();
        {
            let pins = index.pins.borrow();
            let live = &pins.entries[&(FillId(1), version.clone())];
            let dead = &pins.entries[&(FillId(2), version.clone())];
            assert_eq!(live.holders[&page.number].counted, Some(SegmentId(0)));
            assert_eq!(dead.holders[&page.number].counted, None);
            assert_eq!(pins.segment_pages.get(&SegmentId(0)), Some(&1));
        }
        clock.advance(std::time::Duration::from_secs(60));
        // Both entries are expired but not swept yet.
        assert!(!index.is_pinned(&page));
        assert_eq!(index.pin_expiry(&page), None);
        index.expire_pins(usize::MAX);
        assert_eq!(segments.pinned_count(), 0);
        let pins = index.pins.borrow();
        assert!(pins.entries.is_empty());
        assert!(pins.page_fills.is_empty(), "sweep drops reverse index rows");
    }

    #[test]
    fn pin_expiry_index_tracks_renewals_releases_and_bounded_sweeps() {
        use super::super::pins::FillId;
        let clock = racer_io::SimClock::new(37);
        let ctx = clock.ctx(0);
        let env = racer_io::Env::new(racer_io::Driver::Uring, ctx.clone());
        let segments = Rc::new(segments(1024, 8));
        let index = Rc::new(index(&env, 256));
        index.set_page_capacity(256).unwrap();
        index.set_pin_capacity_percent(100).unwrap();
        let _clock = SegmentClock::new(index.clone(), segments, 1);
        let version = descriptor("ordered-expiry", 17).version;
        let now = ctx.clock.wall_now();
        for fill in 0..128 {
            index
                .reserve_pin_pages(
                    FillId(fill),
                    &version,
                    &page_set(&[0]),
                    now + std::time::Duration::from_secs(if fill < 2 { 10 } else { 60 }),
                )
                .unwrap();
        }
        for seconds in 61..80 {
            index
                .renew_pin(
                    FillId(127),
                    &version,
                    now + std::time::Duration::from_secs(seconds),
                )
                .unwrap();
        }
        let generation = index.generation();
        for _ in 0..10 {
            index.expire_pins(usize::MAX);
        }
        assert_eq!(
            index.generation(),
            generation,
            "live pins do not dirty idle checkpoints"
        );
        {
            let pins = index.pins.borrow();
            assert_eq!(pins.expirations.len(), 3);
            assert_eq!(
                pins.expirations
                    .values()
                    .map(|keys| keys.len())
                    .sum::<usize>(),
                128
            );
            assert!(pins.deferred.is_empty());
        }
        clock.advance(std::time::Duration::from_secs(11));
        index.expire_pins(0);
        assert_eq!(
            index.generation(),
            generation,
            "zero budget does not mutate expired entries"
        );
        assert_eq!(index.pins.borrow().entries.len(), 128);
        index.expire_pins(1);
        assert_ne!(
            index.generation(),
            generation,
            "expiry dirties checkpoint state"
        );
        assert_eq!(index.pins.borrow().entries.len(), 127);
        index.expire_pins(1);
        assert_eq!(index.pins.borrow().entries.len(), 126);
        index.expire_pins(usize::MAX);
        assert_eq!(
            index.pins.borrow().entries.len(),
            126,
            "future pins are untouched"
        );
        let epoch = super::super::pins::PinEpoch(index.state.borrow().pages.last_hold_id());
        index.release_pin_pages(FillId(127), &version, &page_set(&[0]), epoch);
        assert_eq!(
            index.pins.borrow().expirations.len(),
            1,
            "release removes its deadline"
        );
        clock.advance(std::time::Duration::from_secs(60));
        index.expire_pins(usize::MAX);
        let pins = index.pins.borrow();
        assert!(pins.entries.is_empty());
        assert!(pins.expirations.is_empty());
    }

    #[test]
    fn same_seed_pin_expiry_ties_release_in_the_same_order() {
        use super::super::pins::FillId;

        fn release_order(seed: u64) -> Vec<FillId> {
            let clock = racer_io::SimClock::new(seed);
            let ctx = clock.ctx(0);
            let env = racer_io::Env::new(racer_io::Driver::Uring, ctx.clone());
            let segments = Rc::new(segments(1024, 8));
            let index = Rc::new(index(&env, 128));
            index.set_page_capacity(128).unwrap();
            index.set_pin_capacity_percent(100).unwrap();
            let _clock = SegmentClock::new(index.clone(), segments, 1);
            let version = descriptor("expiry-ties", 17).version;
            let ttl = std::time::Duration::from_secs(10);
            let until = ctx.clock.wall_now() + ttl;
            for fill in 0..64 {
                index
                    .reserve_pin_pages(FillId(fill), &version, &page_set(&[0]), until)
                    .unwrap();
            }
            assert_eq!(
                index.pins.borrow().expirations.len(),
                1,
                "all deadlines tie"
            );
            clock.advance(ttl);
            let mut order = Vec::new();
            let mut pins = index.pins.borrow_mut();
            let mut state = index.state_mut();
            while pins.expire(&mut state.pages, &ctx.clock, 3, |(fill, _)| {
                order.push(fill)
            }) != 0
            {}
            assert_eq!(order.len(), 64);
            assert!(pins.entries.is_empty());
            assert!(pins.expirations.is_empty());
            assert_eq!(state.pages.holds_unused(), 0);
            order
        }

        for seed in [43, 47] {
            assert_eq!(release_order(seed), release_order(seed), "seed {seed}");
        }
    }

    #[test]
    fn pagewise_pin_release_removes_only_its_member_and_disk_hold() {
        use super::super::pins::FillId;
        let env = racer_io::Env::host();
        // Each unpublished pin reserves a segment, plus one free reserve.
        let segments = Rc::new(segments(1024, 257));
        let index = Rc::new(index(&env, 512));
        index.set_page_capacity(512).unwrap();
        index.set_pin_capacity_percent(100).unwrap();
        let _clock = SegmentClock::new(index.clone(), segments, 1);
        let version = descriptor("pagewise-release", 17).version;
        let until = env.ctx.clock.wall_now() + std::time::Duration::from_secs(60);
        let mut epochs = Vec::new();
        for number in 0..256 {
            epochs.push(
                index
                    .reserve_pin_pages(FillId(1), &version, &page_set(&[number]), until)
                    .unwrap(),
            );
        }
        // Release alternating low/high pages, not just a removable prefix.
        let order: Vec<_> = (0..128).flat_map(|number| [number, 255 - number]).collect();
        for (removed, number) in order.into_iter().enumerate() {
            index.release_pin_pages(
                FillId(1),
                &version,
                &page_set(&[number]),
                epochs[number as usize],
            );
            let pins = index.pins.borrow();
            let remaining = 255 - removed;
            assert_eq!(pins.members, remaining);
            assert_eq!(index.state.borrow().pages.holds_unused(), remaining);
            if remaining == 0 {
                assert!(pins.entries.is_empty());
                assert!(pins.expirations.is_empty());
            } else {
                let pin = &pins.entries[&(FillId(1), version.clone())];
                assert_eq!(pin.pages.len(), remaining);
                assert_eq!(pin.holders.len(), remaining);
                assert_eq!(pin.ids.len(), remaining);
                assert!(!pin.pages.contains(&crate::model::PageNumber(number)));
            }
        }
        assert!(index.pins.borrow().page_fills.is_empty());
    }

    #[test]
    fn pin_renewal_preserves_holders_and_never_recreates_an_expired_entry() {
        use super::super::pins::FillId;
        let clock = racer_io::SimClock::new(41);
        let ctx = clock.ctx(0);
        let env = racer_io::Env::new(racer_io::Driver::Uring, ctx.clone());
        let segments = Rc::new(segments(1024, 8));
        let index = Rc::new(index(&env, 16));
        index.set_page_capacity(16).unwrap();
        index.set_pin_capacity_percent(100).unwrap();
        let _clock = SegmentClock::new(index.clone(), segments, 1);
        let version = descriptor("renewal-boundary", 17).version;
        let first = ctx.clock.wall_now() + std::time::Duration::from_secs(10);
        let later = first + std::time::Duration::from_secs(20);
        let epoch = index
            .reserve_pin_pages(FillId(1), &version, &page_set(&[0]), first)
            .unwrap();
        index
            .reserve_pin_pages(FillId(1), &version, &page_set(&[0]), first)
            .unwrap();
        clock.advance(std::time::Duration::from_secs(9));
        index.renew_pin(FillId(1), &version, later).unwrap();
        {
            let pins = index.pins.borrow();
            let pin = &pins.entries[&(FillId(1), version.clone())];
            let holder = pin.holders[&crate::model::PageNumber(0)];
            assert_eq!(holder.count, 2);
            assert_eq!(holder.since, epoch);
            assert_eq!(pin.ids.len(), 1);
            assert_eq!(pins.members, 1);
            assert_eq!(pins.expirations.len(), 1);
        }
        index.release_pin_pages(FillId(1), &version, &page_set(&[0]), epoch);
        clock.advance(std::time::Duration::from_secs(1));
        index.expire_pins(usize::MAX);
        assert_eq!(
            index.pins.borrow().entries.len(),
            1,
            "old deadline was removed"
        );
        clock.advance(std::time::Duration::from_secs(20));
        let generation = index.generation();
        assert_eq!(
            index.renew_pin(
                FillId(1),
                &version,
                later + std::time::Duration::from_secs(60)
            ),
            Err(Error::Unavailable)
        );
        assert_eq!(
            index.generation(),
            generation,
            "failed renewal does not mutate"
        );
        assert_eq!(
            index.pins.borrow().entries[&(FillId(1), version.clone())].holders
                [&crate::model::PageNumber(0)]
                .count,
            1
        );
        // Releasing after the exact expiry boundary must not underflow a
        // zero-holder entry recreated by renewal.
        index.release_pin_pages(FillId(1), &version, &page_set(&[0]), epoch);
        assert!(index.pins.borrow().entries.is_empty());
        assert_eq!(index.state.borrow().pages.holds_unused(), 0);
        assert_eq!(
            index.renew_pin(
                FillId(1),
                &version,
                later + std::time::Duration::from_secs(60)
            ),
            Err(Error::Unavailable)
        );
        assert!(index.pins.borrow().entries.is_empty());
    }

    #[test]
    #[should_panic(expected = "stored pinned page must reference a live segment")]
    fn publishing_a_pinned_page_to_a_free_segment_is_an_invariant_failure() {
        use super::super::pins::FillId;
        let env = racer_io::Env::host();
        let segments = Rc::new(segments(1024, 4));
        let index = Rc::new(index(&env, 8));
        index.set_page_capacity(8).unwrap();
        index.set_pin_capacity_percent(100).unwrap();
        let _clock = SegmentClock::new(index.clone(), segments, 1);
        let (page, entry) = indexed(descriptor("invalid-pinned-location", 17), 0);
        let until = env.ctx.clock.wall_now() + std::time::Duration::from_secs(60);
        index
            .reserve_pin_pages(FillId(1), &page.version, &page_set(&[0]), until)
            .unwrap();
        // Publication requires a validated append location. A free segment
        // violates that contract and must not silently lose pin protection.
        index.publish(page, entry).unwrap();
    }

    #[test]
    fn hold_page_holders_share_and_release_individual_pages() {
        let env = racer_io::Env::host();
        let segments = Rc::new(segments(1024, 6));
        let index = Rc::new(index(&env, 8));
        index.set_page_capacity(6).unwrap();
        let _clock = SegmentClock::new(index.clone(), segments.clone(), 1);
        let (page, entry) = indexed(descriptor("held", 17), 0);
        drop(segments.append(1024).unwrap());
        index.publish(page.clone(), entry).unwrap();
        let version = page.version.clone();
        let at = |number| PageId {
            version: version.clone(),
            number: crate::model::PageNumber(number),
        };
        let until = racer_io::Clock::host().wall_now() + std::time::Duration::from_secs(60);
        // One reader holds 0..3 and another independently holds 0 and 2.
        let epoch = index
            .reserve_hold_pages(&version, &page_set(&[0, 1, 2]), until)
            .unwrap();
        let read = index
            .reserve_hold_pages(&version, &page_set(&[0, 2]), until)
            .unwrap();
        assert!(read >= epoch, "a reservation never takes an older epoch");
        assert_eq!(index.hold_holders(&at(0)), 2);
        assert_eq!(index.hold_holders(&at(1)), 1);
        assert_eq!(index.hold_holders(&at(2)), 2);
        // Extension renews only; it adds no holders.
        index.extend_hold(&version, until).unwrap();
        assert_eq!(index.hold_holders(&at(0)), 2);
        let other = descriptor("other", 17).version;
        assert_eq!(index.reserve_hold(&other, 2, until), Err(Error::Overloaded));
        // The second reader's release leaves the shared pages held by the first.
        index.release_hold_pages(&version, &page_set(&[0, 2]), epoch);
        assert!(index.is_held(&at(0)));
        assert!(index.is_held(&at(2)));
        assert_eq!(index.hold_holders(&at(0)), 1);
        assert!(!index.can_evict(SegmentId(0)));
        // Releasing the last holder makes the published page evictable and
        // returns its capacity; unknown pages are ignored.
        index.release_hold_pages(&version, &page_set(&[0, 1, 9]), epoch);
        assert!(!index.is_held(&at(0)));
        assert!(!index.is_held(&at(1)));
        assert_eq!(index.held_page_expiry(&at(0)), None);
        assert_eq!(index.hold_holders(&at(0)), 0);
        assert!(index.can_evict(SegmentId(0)));
        assert!(index.is_held(&at(2)));
        index.reserve_hold(&other, 2, until).unwrap();
        // The last page leaving removes the whole hold.
        index.release_hold_pages(&version, &page_set(&[2]), epoch);
        assert_eq!(index.hold_expiry(&version), None);
        index.release_hold_pages(&version, &page_set(&[2]), epoch);
        assert_eq!(index.hold_expiry(&version), None);
    }

    #[test]
    fn release_hold_pages_batches_across_reservations() {
        let env = racer_io::Env::host();
        let segments = Rc::new(segments(1024, 64));
        let index = Rc::new(index(&env, 64));
        index.set_page_capacity(64).unwrap();
        let _clock = SegmentClock::new(index.clone(), segments.clone(), 1);
        let (page, entry) = indexed(descriptor("batched", 17), 0);
        drop(segments.append(1024).unwrap());
        index.publish(page.clone(), entry).unwrap();
        let version = page.version.clone();
        let at = |number| PageId {
            version: version.clone(),
            number: crate::model::PageNumber(number),
        };
        let until = racer_io::Clock::host().wall_now() + std::time::Duration::from_secs(60);
        // Two reservations add members under two disk holds.
        let first = index
            .reserve_hold_pages(&version, &page_set(&[0, 1, 2, 3]), until)
            .unwrap();
        let second = index
            .reserve_hold_pages(&version, &page_set(&[4, 5, 6]), until)
            .unwrap();
        assert!(second > first);
        // One release spans both disk holds and empties the first.
        index.release_hold_pages(&version, &page_set(&[0, 1, 2, 3, 5]), second);
        for number in [0, 1, 2, 3, 5] {
            assert!(!index.is_held(&at(number)), "page {number}");
        }
        for number in [4, 6] {
            assert_eq!(index.hold_holders(&at(number)), 1);
        }
        assert!(index.can_evict(SegmentId(0)));
        assert!(index.hold_expiry(&version).is_some());
        // Releasing the rest removes the entry.
        index.release_hold_pages(&version, &page_set(&[4, 6]), second);
        assert_eq!(index.hold_expiry(&version), None);
        assert_eq!(index.hold_epoch(&version), None);
    }

    #[test]
    fn stale_hold_page_release_cannot_drop_a_replacement_holder() {
        let clock = racer_io::SimClock::new(29);
        let sim_env = clock.ctx(0);
        let env = racer_io::Env::new(racer_io::Driver::Uring, sim_env.clone());
        let sim_ctx = sim_env.clone();
        let segments = Rc::new(segments(1024, 6));
        let index = Rc::new(index(&env, 8));
        index.set_page_capacity(6).unwrap();
        let _clock = SegmentClock::new(index.clone(), segments.clone(), 1);
        let (page, entry) = indexed(descriptor("held", 17), 0);
        drop(segments.append(1024).unwrap());
        index.publish(page.clone(), entry).unwrap();
        let version = page.version.clone();
        let ttl = std::time::Duration::from_secs(10);
        // A read holds page 0, then its hold expires before it delivers.
        let original = index
            .reserve_hold_pages(&version, &page_set(&[0]), sim_ctx.clock.wall_now() + ttl)
            .unwrap();
        clock.advance(ttl + std::time::Duration::from_secs(1));
        assert_eq!(index.hold_holders(&page), 0);
        // Another reader re-reserves the page; the expired entry is
        // pruned and the replacement is a new epoch.
        let until = sim_ctx.clock.wall_now() + ttl;
        let replacement = index
            .reserve_hold_pages(&version, &page_set(&[0]), until)
            .unwrap();
        assert_ne!(replacement, original);
        assert_eq!(index.hold_holders(&page), 1);
        // The original read's delayed release must not consume that holder.
        index.release_hold_pages(&version, &page_set(&[0]), original);
        assert_eq!(index.hold_holders(&page), 1);
        assert!(index.is_held(&page));
        assert_eq!(index.held_page_expiry(&page), Some(until));
        assert!(!index.can_evict(SegmentId(0)));
        // The replacement's own release still works.
        index.release_hold_pages(&version, &page_set(&[0]), replacement);
        assert!(!index.is_held(&page));
        assert_eq!(index.hold_expiry(&version), None);
        assert!(index.can_evict(SegmentId(0)));
    }

    #[test]
    fn hold_epoch_changes_with_every_reservation_but_not_extension() {
        let env = racer_io::Env::host();
        let segments = Rc::new(segments(1024, 6));
        let index = Rc::new(index(&env, 8));
        index.set_page_capacity(6).unwrap();
        let _clock = SegmentClock::new(index.clone(), segments.clone(), 1);
        let (page, entry) = indexed(descriptor("held", 17), 0);
        drop(segments.append(1024).unwrap());
        index.publish(page.clone(), entry).unwrap();
        let version = page.version.clone();
        let until = racer_io::Clock::host().wall_now() + std::time::Duration::from_secs(60);
        let first = index
            .reserve_hold_pages(&version, &page_set(&[0]), until)
            .unwrap();
        index.extend_hold(&version, until).unwrap();
        assert_eq!(index.hold_epoch(&version), Some(first));
        // Releasing the last page removes the entry; the next reservation is
        // a new lifetime and a repeated release of the first is ignored.
        index.release_hold_pages(&version, &page_set(&[0]), first);
        assert_eq!(index.hold_epoch(&version), None);
        let second = index
            .reserve_hold_pages(&version, &page_set(&[0]), until)
            .unwrap();
        assert_ne!(second, first);
        index.release_hold_pages(&version, &page_set(&[0]), first);
        assert_eq!(index.hold_holders(&page), 1);
        // A reservation into a live entry also takes a newer epoch, which
        // still releases pages that joined earlier.
        let mut unpublished = page.clone();
        unpublished.number = crate::model::PageNumber(1);
        let joined = index
            .reserve_hold_pages(&version, &page_set(&[1]), until)
            .unwrap();
        assert!(joined > second);
        assert_eq!(index.hold_epoch(&version), Some(joined));
        index.release_hold_pages(&version, &page_set(&[0]), joined);
        assert_eq!(index.hold_holders(&page), 0);
        // Whole release followed by re-reservation starts a new membership.
        index.release_hold(&version).unwrap();
        assert_eq!(index.hold_epoch(&version), None);
        let third = index
            .reserve_hold_pages(&version, &page_set(&[1]), until)
            .unwrap();
        assert!(third > joined);
        index.release_hold_pages(&version, &page_set(&[1]), second);
        index.release_hold_pages(&version, &page_set(&[1]), joined);
        assert!(index.is_held(&unpublished));
        index.release_hold_pages(&version, &page_set(&[1]), third);
        assert!(!index.is_held(&unpublished));
    }

    #[test]
    fn whole_hold_release_drops_unpublished_pages_and_keeps_published_counts() {
        let env = racer_io::Env::host();
        let segments = Rc::new(segments(1024, 6));
        let index = Rc::new(index(&env, 8));
        index.set_page_capacity(6).unwrap();
        let _clock = SegmentClock::new(index.clone(), segments.clone(), 1);
        let (page, entry) = indexed(descriptor("held", 17), 0);
        drop(segments.append(1024).unwrap());
        index.publish(page.clone(), entry).unwrap();
        let mut unpublished = page.clone();
        unpublished.number = crate::model::PageNumber(1);
        let until = racer_io::Clock::host().wall_now() + std::time::Duration::from_secs(60);
        let epoch = index
            .reserve_hold_pages(&page.version, &page_set(&[0, 1]), until)
            .unwrap();
        index
            .reserve_hold_pages(&page.version, &page_set(&[0, 1]), until)
            .unwrap();
        index.release_hold(&page.version).unwrap();
        assert!(!index.is_held(&unpublished));
        assert_eq!(index.hold_holders(&unpublished), 0);
        assert_eq!(index.hold_holders(&page), 2);
        index.release_hold_pages(&page.version, &page_set(&[0, 1]), epoch);
        assert!(index.is_held(&page));
        index.release_hold_pages(&page.version, &page_set(&[0]), epoch);
        assert_eq!(index.hold_expiry(&page.version), None);
    }

    #[test]
    fn hold_pages_sort_dedup_insert_and_union() {
        let pages = page_set(&[5, 1, 3, 1]);
        assert_eq!(pages, page_set(&[1, 3, 5]));
        assert_eq!(pages.len(), 3);
        assert!(pages.contains(crate::model::PageNumber(3)));
        assert!(!pages.contains(crate::model::PageNumber(2)));
        let mut grown = pages.clone();
        grown.insert(crate::model::PageNumber(7));
        grown.insert(crate::model::PageNumber(2));
        grown.insert(crate::model::PageNumber(3));
        assert_eq!(grown, page_set(&[1, 2, 3, 5, 7]));
        assert_eq!(
            pages.union(&page_set(&[0, 3, 9])),
            page_set(&[0, 1, 3, 5, 9])
        );
        assert_eq!(pages.union(&page_set(&[])), pages);
        assert!(super::super::holds::HoldPages::prefix(0).is_empty());
        assert_eq!(super::super::holds::HoldPages::prefix(2), page_set(&[0, 1]));
    }

    #[test]
    fn page_set_hold_ignores_cached_nonmember_and_charges_only_members() {
        let env = racer_io::Env::host();
        let segments = Rc::new(segments(1024, 8));
        let index = Rc::new(index(&env, 8));
        index.set_page_capacity(2).unwrap();
        let _clock = SegmentClock::new(index.clone(), segments.clone(), 1);
        let (cached, entry) = indexed(descriptor("primary", 2 * crate::model::PAGE_BYTES), 0);
        drop(segments.append(1024).unwrap());
        index.publish(cached.clone(), entry).unwrap();
        let mut primary = cached.clone();
        primary.number = crate::model::PageNumber(1);
        let until = racer_io::Clock::host().wall_now() + std::time::Duration::from_secs(60);
        index
            .reserve_hold_pages(&cached.version, &page_set(&[]), until)
            .unwrap();
        assert_eq!(
            index.hold_expiry(&cached.version),
            None,
            "empty set pins nothing"
        );
        index
            .reserve_hold_pages(&cached.version, &page_set(&[1]), until)
            .unwrap();
        assert!(!index.is_held(&cached), "cached nonmember stays evictable");
        assert!(index.is_held(&primary));
        assert_eq!(index.hold_unused(), 1, "the missing member keeps its slot");
        assert!(index.can_evict(SegmentId(0)));
        // Capacity 2 holds the cached page plus the reserved member slot.
        assert!(matches!(
            index.reserve_page_for(&probe()),
            Err(Error::Overloaded)
        ));
        let (_, mut entry) = indexed(descriptor("primary", 2 * crate::model::PAGE_BYTES), 1);
        drop(segments.append(1024).unwrap());
        entry.location.extent = Extent::new(1024, 512).unwrap();
        let ticket = index.reserve_page_for(&primary).unwrap();
        ticket.publish(primary.clone(), entry).unwrap();
        assert_eq!(index.held_page_expiry(&primary), Some(until));
        assert_eq!(index.held_page_expiry(&cached), None);
        assert_eq!(index.hold_unused(), 0);
        assert_eq!(index.held_snapshot().pages, 1);
        index.release_hold(&cached.version).unwrap();
        assert_eq!(index.held_page_expiry(&primary), Some(until));
        assert!(!index.is_held(&cached));
    }

    /// Releasing a page while its held write is in flight returns only that
    /// page's capacity: the write keeps the entry alive, but no longer offsets
    /// the unused reservation of the pages still held.
    #[test]
    fn released_page_with_held_write_in_flight_keeps_other_members_reserved() {
        let env = racer_io::Env::host();
        let segments = Rc::new(segments(1024, 8));
        let index = Rc::new(index(&env, 8));
        index.set_page_capacity(4).unwrap();
        let _clock = SegmentClock::new(index.clone(), segments.clone(), 1);
        let version = descriptor("inflight", 2 * crate::model::PAGE_BYTES).version;
        let at = |number| PageId {
            version: version.clone(),
            number: crate::model::PageNumber(number),
        };
        let until = racer_io::Clock::host().wall_now() + std::time::Duration::from_secs(60);
        let epoch = index
            .reserve_hold_pages(&version, &page_set(&[0, 1]), until)
            .unwrap();
        assert_eq!(index.hold_unused(), 2);
        let mut writing = index.reserve_page_for(&at(0)).unwrap();
        assert_eq!(
            index.hold_unused(),
            2,
            "a ticket charges the hold until it appends"
        );
        let _lease = writing.append(&at(0), &segments, 512).unwrap();
        assert_eq!(index.hold_unused(), 1);
        index.release_hold_pages(&version, &page_set(&[0]), epoch);
        assert!(!index.is_held(&at(0)));
        assert_eq!(index.hold_unused(), 1, "page 1 keeps its reservation");
        assert_eq!(index.hold_epoch(&version), Some(epoch));
        // Ordinary writes cannot take page 1's slot.
        let ordinary = [
            index.reserve_page_for(&probe()).unwrap(),
            index.reserve_page_for(&probe()).unwrap(),
        ];
        assert!(matches!(
            index.reserve_page_for(&probe()),
            Err(Error::Overloaded)
        ));
        let mut held = index.reserve_page_for(&at(1)).unwrap();
        let _held_lease = held.append(&at(1), &segments, 512).unwrap();
        assert_eq!(index.hold_unused(), 0);
        drop((held, ordinary));
        assert_eq!(index.hold_unused(), 1);
        // Releasing the last member ends the hold; page 0's write still owns
        // its entry until it completes.
        index.release_hold_pages(&version, &page_set(&[1]), epoch);
        assert_eq!(index.hold_epoch(&version), None);
        assert_eq!(index.hold_unused(), 0);
        drop(writing);
        index.release_hold(&version).unwrap();
    }

    #[test]
    fn page_set_hold_counts_cached_members_and_unions_earlier_promises() {
        let env = racer_io::Env::host();
        let segments = Rc::new(segments(1024, 8));
        let index = Rc::new(index(&env, 8));
        index.set_page_capacity(6).unwrap();
        let _clock = SegmentClock::new(index.clone(), segments.clone(), 1);
        let (cached, entry) = indexed(descriptor("union", 3 * crate::model::PAGE_BYTES), 0);
        drop(segments.append(1024).unwrap());
        index.publish(cached.clone(), entry).unwrap();
        let until = racer_io::Clock::host().wall_now() + std::time::Duration::from_secs(60);
        index
            .reserve_hold_pages(&cached.version, &page_set(&[0, 2]), until)
            .unwrap();
        assert_eq!(index.held_page_expiry(&cached), Some(until));
        assert_eq!(
            index.hold_unused(),
            1,
            "the cached member covers its own charge"
        );
        let later = until + std::time::Duration::from_secs(30);
        index
            .reserve_hold_pages(&cached.version, &page_set(&[1]), later)
            .unwrap();
        assert_eq!(index.hold_unused(), 2, "union keeps page 2 and adds page 1");
        for number in 0..3 {
            let mut page = cached.clone();
            page.number = crate::model::PageNumber(number);
            assert!(index.is_held(&page));
        }
        assert_eq!(index.hold_expiry(&cached.version), Some(later));
        index.extend_hold(&cached.version, until).unwrap();
        assert_eq!(
            index.hold_unused(),
            2,
            "extension keeps every promised page"
        );
        assert_eq!(index.hold_expiry(&cached.version), Some(later));
        let mut other = descriptor("other", crate::model::PAGE_BYTES).version;
        other.etag = crate::model::StrongEtag::test_value("other-union");
        assert_eq!(
            index.reserve_hold_pages(&other, &page_set(&[0]), until),
            Err(Error::Overloaded),
            "three members already reach the hold limit"
        );
        index.release_hold(&cached.version).unwrap();
        assert_eq!(index.hold_unused(), 0);
        assert_eq!(index.held_page_expiry(&cached), Some(later));
        index
            .reserve_hold_pages(&other, &page_set(&[0]), until)
            .unwrap();
    }

    #[test]
    fn restored_hold_rebuilds_sorted_page_set_from_unordered_visits() {
        let env = racer_io::Env::host();
        let segments = Rc::new(segments(1024, 64));
        let index = Rc::new(index(&env, 64));
        let _clock = SegmentClock::new(index.clone(), segments.clone(), 1);
        let count = 40u64;
        let bytes = count * crate::model::PAGE_BYTES;
        let (first, _) = indexed(descriptor("many", bytes), 0);
        for number in 0..count {
            let (mut page, entry) = indexed(descriptor("many", bytes), number);
            page.number = crate::model::PageNumber(number);
            drop(segments.append(1024).unwrap());
            index.publish(page, entry).unwrap();
        }
        let held: Vec<u64> = (0..count).rev().step_by(3).collect();
        let until = racer_io::Clock::host().wall_now() + std::time::Duration::from_secs(60);
        index
            .reserve_hold_pages(&first.version, &page_set(&held), until)
            .unwrap();
        let mut snapshots = Vec::new();
        let mut remaining = usize::MAX;
        index
            .snapshot_holds(&mut snapshots, &mut remaining)
            .unwrap();
        index.clear_holds();
        index.restore_holds(&snapshots).unwrap();
        let holds = index.holds.borrow();
        let hold = &holds.entries[&first.version];
        assert_eq!(hold.pages, page_set(&held));
        let restored: Vec<u64> = hold.pages.iter().map(|p| p.0).collect();
        let mut expected = held.clone();
        expected.sort_unstable();
        assert_eq!(restored, expected);
        assert_eq!(hold.holders.len(), held.len());
    }

    #[test]
    fn restored_sparse_hold_counts_only_held_pages_at_capacity_edge() {
        let env = racer_io::Env::host();
        let segments = Rc::new(segments(1024, 8));
        let index = Rc::new(index(&env, 8));
        index.set_page_capacity(4).unwrap();
        let _clock = SegmentClock::new(index.clone(), segments.clone(), 1);
        let (first, _) = indexed(descriptor("sparse", 3 * crate::model::PAGE_BYTES), 0);
        let mut pages = Vec::new();
        for number in 0..3u64 {
            let (mut page, entry) =
                indexed(descriptor("sparse", 3 * crate::model::PAGE_BYTES), number);
            page.number = crate::model::PageNumber(number);
            drop(segments.append(1024).unwrap());
            index.publish(page.clone(), entry).unwrap();
            pages.push(page);
        }
        let until = racer_io::Clock::host().wall_now() + std::time::Duration::from_secs(60);
        index
            .reserve_hold_pages(&first.version, &page_set(&[1]), until)
            .unwrap();
        assert_eq!(index.held_snapshot().pages, 1);
        let mut snapshots = Vec::new();
        let mut remaining = usize::MAX;
        index
            .snapshot_holds(&mut snapshots, &mut remaining)
            .unwrap();
        let image = index.snapshot().unwrap();
        index.clear_holds();
        // Three cached pages exceed the limit of two; one held page does not.
        index
            .validate_restored_holds(&image, &snapshots, segments.count())
            .unwrap();
        index.restore_holds(&snapshots).unwrap();
        assert!(!index.is_held(&pages[0]), "nonmember stays evictable");
        // Only the remaining duration is restored; the wall deadline is
        // recomputed from it and so cannot be later than the original.
        let restored = index.held_page_expiry(&pages[1]).unwrap();
        assert!(restored <= until + std::time::Duration::from_secs(1));
        assert!(restored + std::time::Duration::from_secs(5) > until);
        assert!(!index.is_held(&pages[2]), "nonmember stays evictable");
        assert_eq!(index.held_snapshot().pages, 1);
    }

    #[test]
    fn held_snapshot_counts_only_live_publications_and_distinct_segments() {
        let env = racer_io::Env::host();
        let segments = Rc::new(segments(1024, 8));
        let index = Rc::new(index(&env, 8));
        let _clock = SegmentClock::new(index.clone(), segments.clone(), 1);
        let until = racer_io::Clock::host().wall_now() + std::time::Duration::from_secs(60);
        let (first, entry) = indexed(descriptor("first", 17), 0);
        index.reserve_hold(&first.version, 2, until).unwrap();
        let pending = index.reserve_page_for(&first).unwrap();
        assert_eq!(index.held_snapshot(), HeldSnapshot::default());
        drop(segments.append(1024).unwrap());
        pending.publish(first.clone(), entry).unwrap();
        let (second, mut entry) = indexed(descriptor("second", 3), 0);
        entry.location.extent = Extent::new(512, 512).unwrap();
        index.publish(second.clone(), entry.clone()).unwrap();
        index.reserve_hold(&second.version, 1, until).unwrap();
        let expected = HeldSnapshot {
            pages: 2,
            payload_bytes: 20,
            segments: 1,
        };
        assert_eq!(index.held_snapshot(), expected);
        assert_eq!(index.held_snapshot(), expected);
        index.release_hold(&first.version).unwrap();
        assert_eq!(index.held_snapshot(), expected);
        index.remove_if_matches(&second, &entry.location);
        assert_eq!(
            index.held_snapshot(),
            HeldSnapshot {
                pages: 1,
                payload_bytes: 17,
                segments: 1
            }
        );
        let mut snapshots = Vec::new();
        let mut remaining = usize::MAX;
        index
            .snapshot_holds(&mut snapshots, &mut remaining)
            .unwrap();
        index.clear_holds();
        index.restore_holds(&snapshots).unwrap();
        assert_eq!(
            index.held_snapshot().payload_bytes,
            17,
            "recovered holds have no job"
        );
        {
            let mut holds = index.holds.borrow_mut();
            let hold = holds.entries.get_mut(&first.version).unwrap();
            hold.until = std::time::UNIX_EPOCH;
            assert!(
                hold.live(&index.clock),
                "monotonic deadline still protects pages"
            );
        }
        assert_eq!(index.held_snapshot().pages, 1);
        index
            .holds
            .borrow_mut()
            .entries
            .get_mut(&first.version)
            .unwrap()
            .monotonic = racer_io::Clock::host().now() - std::time::Duration::from_secs(1);
        assert_eq!(index.held_snapshot(), HeldSnapshot::default());
        assert!(
            index.lookup(&first).unwrap().is_some(),
            "expiry need not evict the page"
        );
    }

    #[test]
    fn hard_hold_rejects_already_evicting_mapping_atomically() {
        let env = racer_io::Env::host();
        let segments = Rc::new(segments(1024, 4));
        let index = Rc::new(index(&env, 8));
        let _clock = SegmentClock::new(index.clone(), segments.clone(), 1);
        let (page, entry) = indexed(descriptor("evicting", 17), 0);
        drop(segments.append(1024).unwrap());
        index.publish(page.clone(), entry).unwrap();
        segments.begin_evict(SegmentId(0)).unwrap();
        let until = racer_io::Clock::host().wall_now() + std::time::Duration::from_secs(60);
        assert_eq!(
            index.reserve_hold(&page.version, 1, until),
            Err(Error::Overloaded)
        );
        assert_eq!(index.hold_expiry(&page.version), None);
        assert_eq!(index.hold_unused(), 0);
    }

    #[test]
    fn hard_hold_partial_failure_preserves_completed_page_and_deadline() {
        let env = racer_io::Env::host();
        let segments = Rc::new(segments(1024, 8));
        let index = Rc::new(index(&env, 8));
        let _clock = SegmentClock::new(index.clone(), segments.clone(), 1);
        let (page, entry) = indexed(descriptor("partial", 17), 0);
        let until = racer_io::Clock::host().wall_now() + std::time::Duration::from_secs(60);
        index.reserve_hold(&page.version, 2, until).unwrap();
        assert_eq!(index.held_page_expiry(&page), None);
        drop(segments.append(1024).unwrap());
        index.publish(page.clone(), entry).unwrap();
        assert_eq!(
            index.reserve_hold(&page.version, 5, until + std::time::Duration::from_secs(60)),
            Err(Error::Overloaded)
        );
        index.release_hold(&page.version).unwrap();
        assert_eq!(index.hold_unused(), 0);
        assert_eq!(index.held_page_expiry(&page), Some(until));
        assert!(index.lookup(&page).unwrap().is_some());
    }

    #[test]
    fn hard_hold_reserves_index_slots_before_payload_and_bounds_ttl() {
        let env = racer_io::Env::host();
        let segments = Rc::new(segments(1024, 8));
        let index = Rc::new(index(&env, 8));
        index.set_page_capacity(4).unwrap();
        let _clock = SegmentClock::new(index.clone(), segments, 1);
        let version = descriptor("held", 17).version;
        let now = racer_io::Clock::host().wall_now();
        assert_eq!(
            index.reserve_hold(&version, 1, now),
            Err(Error::InvalidConfiguration)
        );
        assert_eq!(
            index.reserve_hold(
                &version,
                1,
                now + super::super::holds::MAX_HOLD_TTL + std::time::Duration::from_secs(1)
            ),
            Err(Error::InvalidConfiguration)
        );
        index
            .reserve_hold(&version, 2, now + std::time::Duration::from_secs(60))
            .unwrap();
        let a = index.reserve_page_for(&probe()).unwrap();
        let b = index.reserve_page_for(&probe()).unwrap();
        assert!(matches!(
            index.reserve_page_for(&probe()),
            Err(Error::Overloaded)
        ));
        let page = PageId {
            version: version.clone(),
            number: crate::model::PageNumber(0),
        };
        let held = index.reserve_page_for(&page).unwrap();
        drop(held);
        drop((a, b));
        index.release_hold(&version).unwrap();
        assert_eq!(index.hold_unused(), 0);
        index
            .reserve_hold(&version, 1, now + std::time::Duration::from_secs(60))
            .unwrap();
        let old_ticket = index.reserve_page_for(&page).unwrap();
        index.remove_cache(&version.object.cache);
        index
            .reserve_hold(&version, 1, now + std::time::Duration::from_secs(60))
            .unwrap();
        drop(old_ticket);
        index.release_hold(&version).unwrap();
        assert_eq!(index.hold_expiry(&version), None);
    }

    #[test]
    fn held_page_segment_is_never_reclaimed() {
        let env = racer_io::Env::host();
        let segments = Rc::new(segments(1024, 4));
        let index = Rc::new(index(&env, 8));
        let _bind = SegmentClock::new(index.clone(), segments.clone(), 1);
        let (held, entry) = indexed(descriptor("held", 17), 0);
        drop(segments.append(1024).unwrap());
        index.publish(held.clone(), entry).unwrap();
        let until = racer_io::Clock::host().wall_now() + std::time::Duration::from_secs(60);
        index.reserve_hold(&held.version, 1, until).unwrap();
        let mut others = Vec::new();
        for segment in 1..4 {
            let (other, entry) = indexed(descriptor(&format!("other{segment}"), 17), segment);
            drop(segments.append(1024).unwrap());
            index.publish(other.clone(), entry).unwrap();
            others.push(other);
        }
        // The reserve asks for every segment; only the unheld ones may go.
        let clock = SegmentClock::new(index.clone(), segments.clone(), 4);
        for _ in 0..4 {
            assert_eq!(clock.reclaim_now(), Err(Error::Overloaded));
        }
        assert!(index.lookup(&held).unwrap().is_some());
        for other in &others {
            assert!(index.lookup(other).unwrap().is_none());
        }
        assert_eq!(
            segments.state(SegmentId(0)).unwrap(),
            page_alloc::SegmentState::Sealed
        );
        assert_eq!(segments.free_count(), 3);
    }

    #[test]
    fn hard_hold_expiry_follows_monotonic_time_only() {
        let env = racer_io::Env::host();
        let segments = Rc::new(segments(1024, 4));
        let virtual_clock = racer_io::ctx::VirtualClock::new();
        let clock = racer_io::Clock::from(virtual_clock.clone());
        let index = Rc::new(Index::new(
            WorkerId(0),
            8,
            crate::test_support::availability(&env),
            clock.clone(),
        ));
        let _clock = SegmentClock::new(index.clone(), segments, 1);
        let version = descriptor("ttl", 17).version;
        index
            .reserve_hold(
                &version,
                1,
                clock.wall_now() + std::time::Duration::from_secs(60),
            )
            .unwrap();
        // A wall step past the requested deadline does not end the hold.
        virtual_clock
            .set_wall_time(clock.wall_now() + std::time::Duration::from_secs(3600))
            .unwrap();
        assert!(index.hold_expiry(&version).is_some());
        assert_eq!(index.hold_unused(), 1);
        virtual_clock
            .advance(std::time::Duration::from_secs(60))
            .unwrap();
        assert_eq!(index.hold_expiry(&version), None);
        assert_eq!(index.hold_unused(), 0);
        assert!(index.holds.borrow().entries.is_empty());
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
    fn second_sight_mixed_segments_use_live_payload_value_not_padding_or_last_read() {
        let env = racer_io::Env::host();
        let segments = Rc::new(segments(1024, 3));
        for _ in 0..3 {
            drop(segments.append(1024).unwrap());
        }
        let index = Rc::new(index(&env, 8));
        let retention = index.retention();
        let (owned, owned_entry) = indexed(descriptor("owned", 100), 0);
        let (cold, cold_entry) = indexed(descriptor("cold", 800), 0);
        let (hot, hot_entry) = indexed(descriptor("hot", 100), 1);
        let (small, small_entry) = indexed(descriptor("small-hot", 10), 2);
        let owner = owned.clone();
        let small_owner = small.clone();
        retention.set_ownership(Rc::new(move |page| page == &owner || page == &small_owner));
        for (page, entry) in [
            (owned.clone(), owned_entry),
            (cold, cold_entry),
            (hot.clone(), hot_entry),
            (small.clone(), small_entry),
        ] {
            index.publish(page, entry).unwrap();
        }
        for _ in 0..3 {
            index.touch(&hot);
        }
        assert_eq!(index.segment_score(SegmentId(0)), 100);
        assert_eq!(index.segment_score(SegmentId(1)), 300);
        assert_eq!(index.segment_score(SegmentId(2)), 10);
        let clock = SegmentClock::new(index.clone(), segments.clone(), 1);
        clock.reclaim_now().unwrap();
        assert!(index.lookup(&small).unwrap().is_none());
        assert!(index.lookup(&owned).unwrap().is_some());
        let clock = SegmentClock::new(index.clone(), segments.clone(), 2);
        clock.reclaim_now().unwrap();
        assert!(index.lookup(&owned).unwrap().is_none());
        assert!(index.lookup(&hot).unwrap().is_some());
    }
    #[test]
    fn second_sight_segment_equal_heat_owned_bias_and_bounded_large_segments() {
        let env = racer_io::Env::host();
        let segments = Rc::new(segments(1024, 2));
        for _ in 0..2 {
            drop(segments.append(1024).unwrap());
        }
        let index = Rc::new(index(&env, 1));
        let (owned, first) = indexed(descriptor("owned", 17), 0);
        let (other, second) = indexed(descriptor("other", 17), 1);
        let owner = owned.clone();
        let retention = index.retention();
        retention.set_ownership(Rc::new(move |page| page == &owner));
        index.publish(owned.clone(), first).unwrap();
        index.publish(other.clone(), second).unwrap();
        SegmentClock::new(index.clone(), segments.clone(), 1)
            .reclaim_now()
            .unwrap();
        assert!(index.lookup(&owned).unwrap().is_some());
        assert!(index.lookup(&other).unwrap().is_none());
        for i in 0..256 {
            let (page, entry) = indexed(descriptor(&format!("extra{i}"), 17), 0);
            index.publish(page, entry).unwrap();
        }
        let calls = Rc::new(Cell::new(0));
        let counted = calls.clone();
        retention.set_ownership(Rc::new(move |_| {
            counted.set(counted.get() + 1);
            true
        }));
        assert_eq!(
            index.segment_score(SegmentId(0)),
            256 * 17 + crate::model::PAGE_BYTES * 4
        );
        assert_eq!(calls.get(), 256);
        // A conservative suffix is still evictable, and removal respects 256 per turn.
        let clock = SegmentClock::new(index.clone(), segments.clone(), 2);
        assert_eq!(clock.reclaim_now(), Err(Error::Overloaded));
        assert_eq!(index.snapshot().unwrap().entries.len(), 1);
        clock.reclaim_now().unwrap();
        assert!(index.snapshot().unwrap().entries.is_empty());
    }
    #[test]
    fn second_sight_sealed_unpublished_write_is_not_a_victim() {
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
        let index = Index::new(WorkerId(0), 4, availability.clone(), env.ctx.clock.clone());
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
        let index = Index::new(WorkerId(0), 4, availability.clone(), env.ctx.clock.clone());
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
        let second = Index::new(WorkerId(1), 4, availability.clone(), env.ctx.clock.clone());
        second.publish_current(forwarded).unwrap();
        let received = second.current(&m.version.object).unwrap().unwrap();
        assert!(received.expires_at.as_system_time() <= SystemTime::now() + Duration::from_secs(4));
    }
}

#[cfg(test)]
mod priority_tests {
    use super::*;
    use crate::model::{CacheKey, StrongEtag};
    use racer_wire::control::{CacheDefinition, CacheId};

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

    fn definition(name: &str, priority: u16) -> CacheDefinition {
        CacheDefinition {
            id: cache(name),
            name: name.into(),
            client_socket: "/client".into(),
            origin_socket: "/origin".into(),
            priority,
            mode: racer_wire::control::CacheMode::Cached,
            origin: None,
        }
    }

    fn index(env: &racer_io::Env, pages: usize, weights: &[(&str, u16)]) -> Rc<Index> {
        let index = Rc::new(Index::new(
            WorkerId(0),
            64,
            crate::test_support::availability_for(
                env,
                weights.iter().map(|(name, _)| cache(name)).collect(),
            ),
            racer_io::Clock::host(),
        ));
        index.set_page_capacity(pages).unwrap();
        let table = crate::priority::Weights::default();
        table.update(
            &weights
                .iter()
                .map(|(name, priority)| definition(name, *priority))
                .collect::<Vec<_>>(),
        );
        index.retention().set_weights(table);
        index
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
                    extent: Extent::new(segment * 4 * PAGE, 512).unwrap(),
                },
            },
        )
    }

    fn publish(index: &Index, cache_name: &str, etag: &str, segment: u64) -> PageId {
        let (page, entry) = page(cache_name, etag, segment);
        index.publish(page.clone(), entry).unwrap();
        page
    }

    /// Per-cache counters must equal a recomputation from live mappings.
    fn assert_accounting(index: &Index) {
        let mut expected = crate::runtime::HashMap::<CacheId, u64>::default();
        index.state.borrow().pages.check();
        for view in index.state.borrow().pages.iter() {
            *expected
                .entry(view.page.version.object.cache.clone())
                .or_default() += PAGE;
        }
        let retention = index.retention();
        for (cache, bytes) in &expected {
            assert_eq!(retention.cache_payload_bytes(cache), *bytes, "{cache:?}");
        }
        let charged: u64 = retention
            .cache_disk(u64::MAX)
            .iter()
            .map(|c| c.resident_bytes)
            .sum();
        assert_eq!(charged, expected.values().sum::<u64>());
        assert_eq!(retention.snapshot().indexed_payload_bytes, charged);
    }

    fn segments(count: usize) -> Rc<Segments> {
        let s = Segments::new(4 * PAGE);
        s.configure(
            4 * PAGE * count as u64,
            count,
            page_alloc::Alignment::new(512, 512, 512).unwrap(),
        )
        .unwrap();
        Rc::new(s)
    }

    #[test]
    fn accounting_tracks_publish_replace_evict_remove_and_restore() {
        let env = racer_io::Env::host();
        let index = index(&env, 4, &[("a", 500), ("b", 500)]);
        let a0 = publish(&index, "a", "0", 0);
        publish(&index, "b", "0", 0);
        publish(&index, "b", "1", 0);
        assert_accounting(&index);
        assert_eq!(index.retention().cache_payload_bytes(&cache("a")), PAGE);
        assert_eq!(index.retention().cache_payload_bytes(&cache("b")), 2 * PAGE);
        // Replacement charges once.
        let (_, entry) = page("a", "0", 1);
        index.publish(a0, entry).unwrap();
        assert_accounting(&index);
        assert_eq!(index.retention().cache_payload_bytes(&cache("a")), PAGE);
        publish(&index, "a", "1", 0);
        assert_accounting(&index);
        assert_eq!(index.state.borrow().pages.len(), 4);
        // Segment removal releases charges too.
        index.remove_bounded(SegmentId(1), 8);
        assert_accounting(&index);
        let snapshot = index.snapshot().unwrap();
        let before = index.retention().cache_disk(u64::MAX);
        // Restore rebuilds accounting from recovered mappings.
        index.restore(snapshot).unwrap();
        assert_accounting(&index);
        assert_eq!(index.retention().cache_disk(u64::MAX), before);
        index.remove_cache(&cache("b"));
        assert_accounting(&index);
        assert_eq!(index.retention().cache_payload_bytes(&cache("b")), 0);
    }

    #[test]
    fn remove_caches_removes_only_listed_caches_in_one_call() {
        let env = racer_io::Env::host();
        let index = index(&env, 8, &[("a", 1), ("b", 1), ("c", 1)]);
        publish(&index, "a", "0", 0);
        publish(&index, "b", "0", 0);
        publish(&index, "c", "0", 0);
        index.remove_caches(&std::collections::HashSet::new());
        assert_eq!(index.state.borrow().pages.len(), 3);
        index.remove_caches(&std::collections::HashSet::from([cache("a"), cache("c")]));
        assert_accounting(&index);
        assert_eq!(index.retention().cache_payload_bytes(&cache("a")), 0);
        assert_eq!(index.retention().cache_payload_bytes(&cache("c")), 0);
        assert_eq!(index.retention().cache_payload_bytes(&cache("b")), PAGE);
        let s = index.state.borrow();
        assert_eq!(s.pages.len(), 1);
        assert!(
            s.pages
                .iter()
                .all(|view| view.page.version.object.cache == cache("b"))
        );
        assert!(s.metadata.keys().all(|v| v.object.cache == cache("b")));
    }

    #[test]
    fn segment_reclaim_prefers_segment_dominated_by_over_share_pages() {
        let env = racer_io::Env::host();
        let segments = segments(2);
        let index = index(&env, 8, &[("a", 900), ("b", 100)]);
        let clock = SegmentClock::new(index.clone(), segments.clone(), 1);
        drop(segments.append(4 * PAGE as usize).unwrap());
        drop(segments.append(4 * PAGE as usize).unwrap());
        let a: Vec<_> = (0..2)
            .map(|n| publish(&index, "a", &n.to_string(), 0))
            .collect();
        let b: Vec<_> = (0..3)
            .map(|n| publish(&index, "b", &n.to_string(), 1))
            .collect();
        for page in &b {
            for _ in 0..8 {
                index.touch(page);
            }
        }
        let retention = index.retention();
        let scoring = retention.scoring_at(racer_io::Clock::host().now(), index.disk_capacity());
        assert!(scoring.over_share(&cache("b")));
        assert!(!scoring.over_share(&cache("a")));
        assert!(
            index.segment_score_with(SegmentId(1), &scoring)
                < index.segment_score_with(SegmentId(0), &scoring)
        );
        drop(scoring);
        clock.reclaim_now().unwrap();
        for page in &a {
            assert!(index.lookup(page).unwrap().is_some());
        }
        for page in &b {
            assert!(index.lookup(page).unwrap().is_none());
        }
        assert_accounting(&index);
    }

    #[test]
    fn live_priority_change_flips_over_share() {
        let env = racer_io::Env::host();
        let index = index(&env, 4, &[("a", 900), ("b", 100)]);
        publish(&index, "a", "0", 0);
        publish(&index, "b", "0", 0);
        let retention = index.retention();
        let capacity = index.disk_capacity();
        assert!(retention.over_share(&cache("b"), capacity));
        assert!(!retention.over_share(&cache("a"), capacity));
        assert!(
            retention
                .weights()
                .update(&[definition("a", 100), definition("b", 900)])
        );
        assert!(retention.over_share(&cache("a"), capacity));
        assert!(!retention.over_share(&cache("b"), capacity));
    }

    /// Publish four `name` pages into one fresh full segment, freeing index
    /// entries first by segment reclaim, as the store does when the index is
    /// full. Returns the pages.
    fn fill_segment(
        index: &Rc<Index>,
        clock: &SegmentClock,
        segments: &Segments,
        name: &str,
        round: usize,
    ) -> Vec<PageId> {
        for _ in 0..8 {
            if index.page_capacity() - index.state.borrow().pages.len() >= 4 {
                break;
            }
            let _ = clock.reclaim_entries();
        }
        let (id, generation) = (0..8)
            .find_map(|_| match segments.append(4 * PAGE as usize) {
                Ok((lease, _)) => Some((lease.id(), lease.generation())),
                Err(_) => {
                    let _ = clock.reclaim_now();
                    None
                }
            })
            .expect("segment space");
        (0..4)
            .map(|n| {
                let (page, mut entry) = page(name, &format!("{round}-{n}"), id.0);
                entry.location.generation = generation;
                index
                    .reserve_page_for(&page)
                    .unwrap()
                    .publish(page.clone(), entry)
                    .unwrap();
                page
            })
            .collect()
    }

    /// Deterministic churn: both caches insert one full segment per round
    /// into a full index. Returns resident pages of ("a", "b") after `rounds`.
    fn churn(index: &Rc<Index>, clock: &SegmentClock, rounds: usize, start: usize) -> (u64, u64) {
        let segments = clock.segments.clone();
        for round in start..start + rounds {
            for name in ["a", "b"] {
                fill_segment(index, clock, &segments, name, round);
            }
            assert_accounting(index);
        }
        let retention = index.retention();
        (
            retention.cache_payload_bytes(&cache("a")) / PAGE,
            retention.cache_payload_bytes(&cache("b")) / PAGE,
        )
    }

    #[test]
    fn index_full_reclaims_over_share_segment_first_and_keeps_holds() {
        let env = racer_io::Env::host();
        // 8 index pages, 4 per segment: "a" (900) is under share, "b" over.
        let index = index(&env, 8, &[("a", 900), ("b", 100)]);
        let clock = SegmentClock::new(index.clone(), segments(8), 1);
        let segments = clock.segments.clone();
        let b = fill_segment(&index, &clock, &segments, "b", 0);
        let a = fill_segment(&index, &clock, &segments, "a", 0);
        // Make the over-share cache hotter: heat alone would evict "a".
        for page in &b {
            for _ in 0..8 {
                index.touch(page);
            }
        }
        assert!(matches!(
            index.reserve_page_for(&page("a", "probe", 0).0),
            Err(Error::Overloaded)
        ));
        clock.reclaim_entries().unwrap();
        assert!(b.iter().all(|page| index.lookup(page).unwrap().is_none()));
        assert!(a.iter().all(|page| index.lookup(page).unwrap().is_some()));
        assert_accounting(&index);
        // A held over-share segment is kept; the under-share one goes instead.
        let b = fill_segment(&index, &clock, &segments, "b", 1);
        let until = racer_io::Clock::host().wall_now() + std::time::Duration::from_secs(60);
        index.reserve_hold(&b[0].version, 1, until).unwrap();
        clock.reclaim_entries().unwrap();
        assert!(index.lookup(&b[0]).unwrap().is_some());
        assert!(a.iter().all(|page| index.lookup(page).unwrap().is_none()));
        assert_accounting(&index);
    }

    #[test]
    fn index_full_reclaim_work_is_bounded_with_many_resident_caches() {
        let env = racer_io::Env::host();
        const PHANTOMS: usize = 3000;
        let index = index(&env, 32, &[("a", 1), ("z", 1)]);
        let clock = SegmentClock::new(index.clone(), segments(16), 1);
        let segments = clock.segments.clone();
        // Many resident caches without index pages, each with weight 1, so
        // "a" stays under share. Every tenth one is over share.
        let mut definitions = vec![definition("a", 60000), definition("z", 0)];
        let phantom = |n: usize| CacheId(format!("phantom-{n}"));
        definitions.extend((0..PHANTOMS).map(|n| CacheDefinition {
            id: phantom(n),
            ..definition("a", 1)
        }));
        let table = crate::priority::Weights::default();
        table.update(&definitions);
        let retention = index.retention();
        retention.set_weights(table);
        let _phantoms: Vec<_> = (0..PHANTOMS)
            .map(|n| retention.indexed_payload(&phantom(n), if n % 10 == 0 { PAGE } else { 1 }))
            .collect();
        let z = fill_segment(&index, &clock, &segments, "z", 0);
        let a: Vec<_> = (0..7)
            .flat_map(|round| fill_segment(&index, &clock, &segments, "a", round))
            .collect();
        let (rebuilds, visits) = retention.pressure_counters();
        clock.reclaim_entries().unwrap();
        let (after_rebuilds, after_visits) = retention.pressure_counters();
        // One scoring pass: at most one pressure-order rebuild and a constant
        // number of candidates, independent of the number of caches.
        assert!(
            after_rebuilds - rebuilds <= 1,
            "{rebuilds} -> {after_rebuilds}"
        );
        assert!(after_visits - visits <= 2, "{visits} -> {after_visits}");
        assert!(z.iter().all(|page| index.lookup(page).unwrap().is_none()));
        assert!(a.iter().all(|page| index.lookup(page).unwrap().is_some()));
    }

    #[test]
    fn index_full_reclaim_follows_live_reweight() {
        let env = racer_io::Env::host();
        let index = index(&env, 8, &[("a", 900), ("b", 100)]);
        let clock = SegmentClock::new(index.clone(), segments(4), 1);
        let segments = clock.segments.clone();
        let a = fill_segment(&index, &clock, &segments, "a", 0);
        let b = fill_segment(&index, &clock, &segments, "b", 0);
        index
            .retention()
            .weights()
            .update(&[definition("a", 100), definition("b", 900)]);
        clock.reclaim_entries().unwrap();
        assert!(a.iter().all(|page| index.lookup(page).unwrap().is_none()));
        assert!(b.iter().all(|page| index.lookup(page).unwrap().is_some()));
    }

    #[test]
    fn priority_zero_keeps_idle_space_but_goes_first_under_pressure() {
        let env = racer_io::Env::host();
        let index = index(&env, 16, &[("a", 1000), ("z", 0)]);
        let clock = SegmentClock::new(index.clone(), segments(8), 1);
        let segments = clock.segments.clone();
        for round in 0..3 {
            fill_segment(&index, &clock, &segments, "z", round);
        }
        // Idle capacity: priority 0 data is still cached.
        assert_eq!(
            index.retention().cache_payload_bytes(&cache("z")),
            12 * PAGE
        );
        for page in fill_segment(&index, &clock, &segments, "a", 0) {
            for _ in 0..8 {
                index.touch(&page);
            }
        }
        for round in 1..4 {
            fill_segment(&index, &clock, &segments, "a", round);
            assert_accounting(&index);
        }
        assert_eq!(index.retention().cache_payload_bytes(&cache("z")), 0);
        assert_eq!(
            index.retention().cache_payload_bytes(&cache("a")),
            16 * PAGE
        );
    }

    #[test]
    fn simulated_churn_converges_to_priority_ratio_and_follows_live_change() {
        let env = racer_io::Env::host();
        let clock = |index: &Rc<Index>| SegmentClock::new(index.clone(), segments(32), 1);
        let index = index(&env, 100, &[("a", 900), ("b", 100)]);
        let eviction = clock(&index);
        let (a, b) = churn(&index, &eviction, 100, 0);
        assert_eq!(a + b, 100);
        assert!((6 * b..=14 * b).contains(&a), "{a}:{b}");
        // Live change: the ratio moves toward the new weights without restart.
        index
            .retention()
            .weights()
            .update(&[definition("a", 100), definition("b", 900)]);
        let (a, b) = churn(&index, &eviction, 100, 100);
        assert!((6 * a..=14 * a).contains(&b), "{a}:{b}");
        let even = self::index(&env, 100, &[("a", 500), ("b", 500)]);
        let eviction = clock(&even);
        let (a, b) = churn(&even, &eviction, 100, 0);
        assert!(a.abs_diff(b) <= 8, "{a}:{b}");
    }
}
