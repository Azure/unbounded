//! Pool-local `CachePrefill` snapshot listing, page pinning, and status reporting.
//!
//! Within each `ClusterCache` pool, [`Placement::prefill_coordinator`] selects a
//! deterministic coordinator node per [`PrefillId`]. Only nodes in that cache's
//! pool execute upstream prefix listing (`?restype=container&comp=list`), ensuring
//! node-scoped Managed Identity credentials and private network paths are respected.
//!
//! For each published [`PrefillDefinition`], the coordinator:
//! 1. Lists matching blobs once (`Snapshot once` semantics) into an immutable
//!    in-memory snapshot of `(key, version, length, content_type)`.
//! 2. Dispatches `PinFill` batches to each page's deterministic primary owner in
//!    the pool (locally via [`crate::prefetch::service::serve_pin_fill`] or over
//!    authenticated peer transport via [`Coordinator::peer_prefetch`]).
//! 3. Re-verifies primary-owner residency via `PinProbe` whenever pool membership
//!    changes, re-filling relocated pages on new primary owners (which pull from
//!    surviving peer replicas before hitting Azure).
//! 4. Reports [`PrefillStatusReport`] snapshots through [`PrefillReport`], staying
//!    completely quiescent (no background timers or pending turns) once all jobs
//!    are `Resident`.

use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashSet},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use indexmap::IndexMap;
use racer_authority::{
    PrefillStatusReport,
    rules::prefills::{
        REASON_FILLING, REASON_INSUFFICIENT_CAPACITY, REASON_LISTING, REASON_ORIGIN_ERROR,
        REASON_ORIGIN_OBJECT_CHANGED, REASON_RESIDENT,
    },
};
use racer_core::prefetch::{FailCode, MAX_OPERATION_PAGES, PageResult, Priority};
use racer_wire::control::{CacheId, MembershipVersion, NodeId, PrefillDefinition, PrefillId};

use crate::{
    control::{PrefillReport, Snapshot},
    error::{Error, Result},
    model::{ObjectId, ObjectVersion, PageNumber, PageSize, RequestId, VersionMetadata},
    origin::azure::list::ListedBlob,
    peer::protocol::{Operation as PeerOperation, PeerResponse, PrefetchAction},
    read::Coordinator,
    runtime::{FixedHash, Reactor, RequestScope},
    security::{OpaqueMetadata, OriginContext},
    topology::{Membership, Placement},
};

/// Maximum list pages fetched per prefix (`5000` blobs/page -> up to `500,000` blobs/prefix).
const MAX_LIST_PAGES_PER_PREFIX: usize = 100;

/// Maximum objects retained in one `CachePrefill` snapshot.
const MAX_SNAPSHOT_OBJECTS: usize = 250_000;

/// Pages dispatched per owner batch so progress updates remain responsive.
const BATCH_PAGES: usize = 64;

/// Per-batch and per-list-page operation timeout.
const OPERATION_TIMEOUT: Duration = Duration::from_secs(60);

/// Minimum interval between intermediate `Filling` progress status emissions.
const PROGRESS_REPORT_INTERVAL: Duration = Duration::from_secs(1);

/// Retry delay when an owner defers pages due to `OwnerBudget` concurrency limits.
const DEFERRED_BACKOFF: Duration = Duration::from_millis(200);

/// Initial retry delay on transient origin, peer, or capacity failures.
const INITIAL_ERROR_BACKOFF: Duration = Duration::from_secs(2);

/// Maximum retry delay on repeated failures.
const MAX_ERROR_BACKOFF: Duration = Duration::from_secs(30);

struct SnapshotObject {
    key: String,
    metadata: VersionMetadata,
    canonical_metadata: Vec<u8>,
    page_count: u64,
    /// Bitset (`1` bit per page) of pages confirmed pinned on their current primary owner.
    pinned_bits: Vec<u64>,
}

impl SnapshotObject {
    fn from_listed(cache: &CacheId, blob: ListedBlob, page_size: PageSize) -> Self {
        let object = ObjectId {
            cache: cache.clone(),
            key: blob.cache_key,
        };
        let version = ObjectVersion {
            object,
            etag: blob.etag,
        };
        let page_count = blob.length.div_ceil(page_size.get());
        let words = usize::try_from(page_count.div_ceil(64)).unwrap_or(0);
        Self {
            key: blob.key,
            metadata: VersionMetadata {
                content_type: blob.content_type,
                version,
                length: blob.length,
            },
            canonical_metadata: blob.canonical_metadata,
            page_count,
            pinned_bits: vec![0; words],
        }
    }

    fn is_pinned(&self, page: u64) -> bool {
        let word = (page / 64) as usize;
        let bit = page % 64;
        self.pinned_bits
            .get(word)
            .is_some_and(|w| (w & (1u64 << bit)) != 0)
    }

    fn set_pinned(&mut self, page: u64, value: bool) {
        let word = (page / 64) as usize;
        let bit = page % 64;
        if let Some(slot) = self.pinned_bits.get_mut(word) {
            if value {
                *slot |= 1u64 << bit;
            } else {
                *slot &= !(1u64 << bit);
            }
        }
    }

    fn clear_all_pinned(&mut self) {
        self.pinned_bits.fill(0);
    }

    fn resident_bytes(&self, page_size: PageSize) -> u64 {
        let mut sum = 0u64;
        for page in 0..self.page_count {
            if self.is_pinned(page) {
                sum = sum.saturating_add(page_bytes(self.metadata.length, page, page_size));
            }
        }
        sum
    }

    fn all_pinned(&self) -> bool {
        (0..self.page_count).all(|p| self.is_pinned(p))
    }

    fn origin_context(&self) -> Result<OriginContext> {
        Ok(OriginContext {
            object: self.metadata.version.object.clone(),
            metadata: Some(OpaqueMetadata::from_header(&self.canonical_metadata)?),
            authorization: None,
        })
    }
}

fn page_bytes(total_length: u64, page: u64, page_size: PageSize) -> u64 {
    let size = page_size.get();
    total_length
        .saturating_sub(page.saturating_mul(size))
        .min(size)
}

enum Stage {
    Listing,
    Filling {
        objects: u64,
        total_bytes: u64,
        blobs: Vec<SnapshotObject>,
    },
    Resident {
        objects: u64,
        total_bytes: u64,
        blobs: Vec<SnapshotObject>,
        needs_verify: bool,
    },
}

struct Job {
    definition: PrefillDefinition,
    stage: Stage,
    status: PrefillStatusReport,
    retry_at: Option<Instant>,
    failures: u32,
    last_progress_report: Option<Instant>,
}

impl Job {
    fn new(definition: PrefillDefinition) -> Self {
        let status = PrefillStatusReport {
            id: definition.id.clone(),
            namespace: definition.namespace.clone(),
            name: definition.name.clone(),
            observed_generation: i64::try_from(definition.generation).unwrap_or(i64::MAX),
            objects: 0,
            total_bytes: 0,
            resident_bytes: 0,
            ready: false,
            reason: REASON_LISTING.into(),
            message: "Listing objects matching key prefixes".into(),
        };
        Self {
            definition,
            stage: Stage::Listing,
            status,
            retry_at: None,
            failures: 0,
            last_progress_report: None,
        }
    }

    fn needs_work(&self) -> bool {
        match &self.stage {
            Stage::Listing | Stage::Filling { .. } => true,
            Stage::Resident { needs_verify, .. } => *needs_verify,
        }
    }

    fn update_status(
        &mut self,
        objects: u64,
        total_bytes: u64,
        resident_bytes: u64,
        ready: bool,
        reason: &str,
        message: String,
    ) -> bool {
        let next = PrefillStatusReport {
            id: self.definition.id.clone(),
            namespace: self.definition.namespace.clone(),
            name: self.definition.name.clone(),
            observed_generation: i64::try_from(self.definition.generation).unwrap_or(i64::MAX),
            objects: i64::try_from(objects).unwrap_or(i64::MAX),
            total_bytes: i64::try_from(total_bytes).unwrap_or(i64::MAX),
            resident_bytes: i64::try_from(resident_bytes).unwrap_or(i64::MAX),
            ready,
            reason: reason.into(),
            message,
        };
        if self.status == next {
            return false;
        }
        self.status = next;
        true
    }
}

#[derive(Default)]
struct State {
    jobs: IndexMap<PrefillId, Job, FixedHash>,
    membership: Option<Arc<Membership>>,
    membership_version: Option<MembershipVersion>,
    page_size: Option<PageSize>,
    dirty_report: bool,
}

/// Worker-local coordinator service for `CachePrefill` resources.
pub(crate) struct Service {
    local: NodeId,
    coordinator: Rc<Coordinator>,
    reactor: Rc<Reactor>,
    reporter: Option<PrefillReport>,
    state: RefCell<State>,
    sleeping: Cell<bool>,
}

struct SleepGuard<'a>(&'a Cell<bool>);

impl Drop for SleepGuard<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

impl Service {
    pub(crate) fn new(
        local: NodeId,
        coordinator: Rc<Coordinator>,
        reactor: Rc<Reactor>,
        reporter: Option<PrefillReport>,
    ) -> Self {
        Self {
            local,
            coordinator,
            reactor,
            reporter,
            state: RefCell::new(State::default()),
            sleeping: Cell::new(false),
        }
    }

    /// True while [`Service::run`] is parked in a backoff timer and safe to wake early.
    pub(crate) fn is_sleeping(&self) -> bool {
        self.sleeping.get()
    }

    /// True when the service has status reports to flush, active work, or a scheduled retry.
    pub(crate) fn needs_turn(&self) -> bool {
        let state = self.state.borrow();
        state.dirty_report || state.jobs.values().any(Job::needs_work)
    }

    /// Reconcile coordinated `CachePrefill` definitions from the latest [`Snapshot`].
    pub(crate) fn reconcile(&self, snapshot: &Snapshot) {
        let mut state = self.state.borrow_mut();
        let membership_changed = state
            .membership_version
            .is_some_and(|prev| prev != snapshot.membership.version);
        state.membership = Some(snapshot.membership.clone());
        state.membership_version = Some(snapshot.membership.version);
        state.page_size = Some(snapshot.page_size);

        let mut coordinated = IndexMap::with_hasher(FixedHash::default());
        for def in &snapshot.prefills {
            if Placement::prefill_coordinator(&snapshot.membership, &def.cache, &def.id).as_ref()
                == Some(&self.local)
            {
                coordinated.insert(def.id.clone(), def.clone());
            }
        }

        let before_len = state.jobs.len();
        state.jobs.retain(|id, _| coordinated.contains_key(id));
        if state.jobs.len() != before_len {
            state.dirty_report = true;
        }

        for (id, def) in coordinated {
            match state.jobs.get_mut(&id) {
                Some(job) if job.definition.generation == def.generation => {
                    job.definition = def;
                    if membership_changed {
                        job.retry_at = None;
                        match &mut job.stage {
                            Stage::Listing => {}
                            Stage::Filling { blobs, .. } => {
                                for blob in blobs {
                                    blob.clear_all_pinned();
                                }
                            }
                            Stage::Resident {
                                blobs,
                                needs_verify,
                                ..
                            } => {
                                if !blobs.is_empty() {
                                    *needs_verify = true;
                                }
                            }
                        }
                    }
                }
                _ => {
                    state.jobs.insert(id, Job::new(def));
                    state.dirty_report = true;
                }
            }
        }
    }

    fn flush_reports(&self) {
        let reports = {
            let mut state = self.state.borrow_mut();
            if !state.dirty_report {
                return;
            }
            state.dirty_report = false;
            state
                .jobs
                .values()
                .map(|job| job.status.clone())
                .collect::<Vec<_>>()
        };
        if let Some(reporter) = &self.reporter {
            reporter(reports);
        }
    }

    fn op_scope(&self, parent: &RequestScope) -> Result<RequestScope> {
        parent.check()?;
        let now = self.reactor.ctx().now();
        let mut bytes = [0u8; 16];
        let _ = self.reactor.ctx().rng.fill(&mut bytes);
        RequestScope::with_clock(
            RequestId(bytes),
            now + OPERATION_TIMEOUT,
            self.reactor.ctx().clock.clone(),
        )
    }

    /// Drive coordinated `CachePrefill` jobs until all are quiescent (`Resident`) or canceled.
    pub(crate) async fn run(self: Rc<Self>, scope: RequestScope) -> Result<()> {
        loop {
            scope.check()?;
            self.flush_reports();

            let now = self.reactor.ctx().now();
            let next_id = {
                let state = self.state.borrow();
                state
                    .jobs
                    .iter()
                    .find(|(_, job)| job.needs_work() && job.retry_at.is_none_or(|at| now >= at))
                    .map(|(id, _)| id.clone())
            };

            if let Some(id) = next_id {
                self.step_job(&id, &scope).await?;
                self.flush_reports();
                continue;
            }

            let earliest_wake = {
                let state = self.state.borrow();
                state
                    .jobs
                    .values()
                    .filter(|job| job.needs_work())
                    .filter_map(|job| job.retry_at)
                    .min()
            };

            let Some(wake_at) = earliest_wake else {
                self.flush_reports();
                return Ok(());
            };

            self.sleeping.set(true);
            let _guard = SleepGuard(&self.sleeping);
            self.reactor.sleep_until(wake_at, &scope).await?;
        }
    }

    async fn step_job(&self, id: &PrefillId, parent: &RequestScope) -> Result<()> {
        enum Action {
            List(PrefillDefinition),
            Verify {
                definition: PrefillDefinition,
                membership: Arc<Membership>,
            },
            Fill {
                definition: PrefillDefinition,
                membership: Arc<Membership>,
            },
        }

        let action = {
            let state = self.state.borrow();
            let Some(job) = state.jobs.get(id) else {
                return Ok(());
            };
            let Some(membership) = state.membership.clone() else {
                return Ok(());
            };
            match &job.stage {
                Stage::Listing => Action::List(job.definition.clone()),
                Stage::Resident {
                    needs_verify: true, ..
                } => Action::Verify {
                    definition: job.definition.clone(),
                    membership,
                },
                Stage::Filling { .. } => Action::Fill {
                    definition: job.definition.clone(),
                    membership,
                },
                Stage::Resident {
                    needs_verify: false,
                    ..
                } => return Ok(()),
            }
        };

        match action {
            Action::List(def) => self.run_list(&def, parent).await,
            Action::Verify {
                definition,
                membership,
            } => self.run_verify(&definition, membership, parent).await,
            Action::Fill {
                definition,
                membership,
            } => self.run_fill(&definition, membership, parent).await,
        }
    }

    async fn run_list(&self, def: &PrefillDefinition, parent: &RequestScope) -> Result<()> {
        let mut seen = HashSet::new();
        let mut listed = Vec::new();

        for prefix in &def.prefixes {
            let mut marker: Option<String> = None;
            let mut pages = 0usize;
            loop {
                parent.check()?;
                if pages >= MAX_LIST_PAGES_PER_PREFIX {
                    self.record_list_error(
                        &def.id,
                        format!(
                            "Prefix {:?} exceeded {} list pages",
                            prefix, MAX_LIST_PAGES_PER_PREFIX
                        ),
                    );
                    return Ok(());
                }
                pages += 1;
                let op_scope = self.op_scope(parent)?;
                let page = match self
                    .coordinator
                    .origin()
                    .list_prefix(&def.cache, prefix, marker.as_deref(), &op_scope)
                    .await
                {
                    Ok(page) => page,
                    Err(Error::Canceled) if parent.check().is_err() => return Err(Error::Canceled),
                    Err(error) => {
                        self.record_list_error(
                            &def.id,
                            format!("Failed to list prefix {:?}: {error}", prefix),
                        );
                        return Ok(());
                    }
                };
                for blob in page.blobs {
                    if seen.insert(blob.key.clone()) {
                        if listed.len() >= MAX_SNAPSHOT_OBJECTS {
                            self.record_list_error(
                                &def.id,
                                format!(
                                    "Matched object count exceeded limit ({MAX_SNAPSHOT_OBJECTS})"
                                ),
                            );
                            return Ok(());
                        }
                        listed.push(blob);
                    }
                }
                match page.next_marker {
                    Some(next) if marker.as_deref() == Some(next.as_str()) => {
                        self.record_list_error(
                            &def.id,
                            format!("Upstream list pagination stalled on prefix {:?}", prefix),
                        );
                        return Ok(());
                    }
                    Some(next) => marker = Some(next),
                    None => break,
                }
            }
        }

        let Some(page_size) = self.state.borrow().page_size else {
            return Ok(());
        };
        let objects = listed.len() as u64;
        let total_bytes = listed
            .iter()
            .fold(0u64, |acc, b| acc.saturating_add(b.length));
        let blobs = listed
            .into_iter()
            .filter(|b| b.length > 0)
            .map(|b| SnapshotObject::from_listed(&def.cache, b, page_size))
            .collect::<Vec<_>>();

        let mut state = self.state.borrow_mut();
        let Some(job) = state.jobs.get_mut(&def.id) else {
            return Ok(());
        };
        if job.definition.generation != def.generation {
            return Ok(());
        }
        job.failures = 0;
        job.retry_at = None;
        if blobs.is_empty() {
            job.stage = Stage::Resident {
                objects,
                total_bytes: 0,
                blobs: Vec::new(),
                needs_verify: false,
            };
            if job.update_status(
                objects,
                0,
                0,
                true,
                REASON_RESIDENT,
                "All matched objects are resident and pinned in cache".into(),
            ) {
                state.dirty_report = true;
            }
        } else {
            job.stage = Stage::Filling {
                objects,
                total_bytes,
                blobs,
            };
            if job.update_status(
                objects,
                total_bytes,
                0,
                false,
                REASON_FILLING,
                "Filling and pinning matched objects in cache".into(),
            ) {
                state.dirty_report = true;
            }
        }
        Ok(())
    }

    fn record_list_error(&self, id: &PrefillId, message: String) {
        let now = self.reactor.ctx().now();
        let mut state = self.state.borrow_mut();
        let Some(job) = state.jobs.get_mut(id) else {
            return;
        };
        let delay = error_backoff(job.failures);
        job.failures = job.failures.saturating_add(1);
        job.retry_at = Some(now + delay);
        if job.update_status(0, 0, 0, false, REASON_ORIGIN_ERROR, message) {
            state.dirty_report = true;
        }
    }

    async fn run_verify(
        &self,
        def: &PrefillDefinition,
        membership: Arc<Membership>,
        parent: &RequestScope,
    ) -> Result<()> {
        let Some(page_size) = self.state.borrow().page_size else {
            return Ok(());
        };
        let mut blobs = {
            let mut state = self.state.borrow_mut();
            let Some(job) = state.jobs.get_mut(&def.id) else {
                return Ok(());
            };
            match &mut job.stage {
                Stage::Resident { blobs, .. } => std::mem::take(blobs),
                _ => return Ok(()),
            }
        };

        let mut probe_failed = false;
        for blob in &mut blobs {
            blob.clear_all_pinned();
            let context = match blob.origin_context() {
                Ok(ctx) => ctx,
                Err(_) => {
                    probe_failed = true;
                    continue;
                }
            };
            let mut by_owner: BTreeMap<NodeId, Vec<u64>> = BTreeMap::new();
            for page in 0..blob.page_count {
                match Placement::primary_owner(
                    &membership,
                    &blob.metadata.version.object,
                    PageNumber(page),
                ) {
                    Some(owner) => by_owner.entry(owner).or_default().push(page),
                    None => probe_failed = true,
                }
            }
            for (owner, pages) in by_owner {
                for chunk in pages.chunks(MAX_OPERATION_PAGES) {
                    parent.check()?;
                    let op_scope = self.op_scope(parent)?;
                    let results = if owner == self.local {
                        crate::prefetch::service::serve_pin_probe(
                            &self.coordinator,
                            &def.id,
                            &blob.metadata.version,
                            chunk,
                            &op_scope,
                        )
                        .await
                    } else {
                        let op = PeerOperation::Prefetch {
                            version: blob.metadata.version.clone(),
                            action: PrefetchAction::PinProbe {
                                prefill: def.id.clone(),
                                pages: chunk.to_vec(),
                            },
                        };
                        match self
                            .coordinator
                            .peer_prefetch(&membership, &owner, &context, &op, &op_scope)
                            .await
                        {
                            Ok(PeerResponse::Prefetch(records)) if records.len() == chunk.len() => {
                                records
                            }
                            Err(Error::Canceled) if parent.check().is_err() => {
                                return Err(Error::Canceled);
                            }
                            _ => {
                                probe_failed = true;
                                continue;
                            }
                        }
                    };
                    for (&page, result) in chunk.iter().zip(results) {
                        if matches!(result, PageResult::Resident | PageResult::Admitted) {
                            blob.set_pinned(page, true);
                        }
                    }
                }
            }
        }

        let resident_bytes = blobs.iter().fold(0u64, |acc, b| {
            acc.saturating_add(b.resident_bytes(page_size))
        });
        let all_pinned = !probe_failed && blobs.iter().all(SnapshotObject::all_pinned);

        let mut state = self.state.borrow_mut();
        let Some(job) = state.jobs.get_mut(&def.id) else {
            return Ok(());
        };
        if job.definition.generation != def.generation {
            return Ok(());
        }
        let (objects, total_bytes) = match &job.stage {
            Stage::Resident {
                objects,
                total_bytes,
                ..
            } => (*objects, *total_bytes),
            _ => return Ok(()),
        };
        if all_pinned {
            job.stage = Stage::Resident {
                objects,
                total_bytes,
                blobs,
                needs_verify: false,
            };
        } else {
            job.stage = Stage::Filling {
                objects,
                total_bytes,
                blobs,
            };
            if job.update_status(
                objects,
                total_bytes,
                resident_bytes,
                false,
                REASON_FILLING,
                "Re-pinning objects after pool membership change".into(),
            ) {
                state.dirty_report = true;
            }
        }
        Ok(())
    }

    async fn run_fill(
        &self,
        def: &PrefillDefinition,
        membership: Arc<Membership>,
        parent: &RequestScope,
    ) -> Result<()> {
        let Some(page_size) = self.state.borrow().page_size else {
            return Ok(());
        };
        let (objects, total_bytes, mut blobs) = {
            let mut state = self.state.borrow_mut();
            let Some(job) = state.jobs.get_mut(&def.id) else {
                return Ok(());
            };
            match &mut job.stage {
                Stage::Filling {
                    objects,
                    total_bytes,
                    blobs,
                } => (*objects, *total_bytes, std::mem::take(blobs)),
                _ => return Ok(()),
            }
        };

        let mut saw_deferred = false;
        let mut deferred_wait: Option<Duration> = None;
        let mut failure_reason: Option<(&'static str, String)> = None;

        for idx in 0..blobs.len() {
            if blobs[idx].all_pinned() {
                continue;
            }
            let context = match blobs[idx].origin_context() {
                Ok(ctx) => ctx,
                Err(error) => {
                    failure_reason.get_or_insert((
                        REASON_ORIGIN_ERROR,
                        format!("Invalid object identity for {:?}: {error}", blobs[idx].key),
                    ));
                    continue;
                }
            };

            let mut by_owner: BTreeMap<NodeId, Vec<u64>> = BTreeMap::new();
            for page in 0..blobs[idx].page_count {
                if blobs[idx].is_pinned(page) {
                    continue;
                }
                match Placement::primary_owner(
                    &membership,
                    &blobs[idx].metadata.version.object,
                    PageNumber(page),
                ) {
                    Some(owner) => by_owner.entry(owner).or_default().push(page),
                    None => {
                        failure_reason.get_or_insert((
                            REASON_ORIGIN_ERROR,
                            format!("No pool owner available for {:?}", blobs[idx].key),
                        ));
                    }
                }
            }

            let blob_key = blobs[idx].key.clone();
            let blob_meta = blobs[idx].metadata.clone();
            for (owner, pages) in by_owner {
                for chunk in pages.chunks(BATCH_PAGES.min(MAX_OPERATION_PAGES)) {
                    parent.check()?;
                    let op_scope = self.op_scope(parent)?;
                    let results = if owner == self.local {
                        crate::prefetch::service::serve_pin_fill(
                            &self.coordinator,
                            &def.id,
                            &blob_meta.version,
                            chunk,
                            &blob_meta,
                            Priority::Normal,
                            membership.clone(),
                            &context,
                            &op_scope,
                        )
                        .await
                    } else {
                        let op = PeerOperation::Prefetch {
                            version: blob_meta.version.clone(),
                            action: PrefetchAction::PinFill {
                                prefill: def.id.clone(),
                                pages: chunk.to_vec(),
                                length: blob_meta.length,
                                content_type: blob_meta.content_type.clone(),
                                priority: Priority::Normal,
                                page_size,
                            },
                        };
                        match self
                            .coordinator
                            .peer_prefetch(&membership, &owner, &context, &op, &op_scope)
                            .await
                        {
                            Ok(PeerResponse::Prefetch(records)) if records.len() == chunk.len() => {
                                records
                            }
                            Ok(PeerResponse::NotFound | PeerResponse::VersionUnavailable) => {
                                failure_reason.get_or_insert((
                                    REASON_ORIGIN_OBJECT_CHANGED,
                                    format!(
                                        "Object {:?} was deleted or modified in origin since snapshot",
                                        blob_key
                                    ),
                                ));
                                continue;
                            }
                            Ok(_) => {
                                failure_reason.get_or_insert((
                                    REASON_ORIGIN_ERROR,
                                    format!(
                                        "Peer {} returned unexpected response while pinning {:?}",
                                        owner.0, blob_key
                                    ),
                                ));
                                continue;
                            }
                            Err(Error::Canceled) if parent.check().is_err() => {
                                return Err(Error::Canceled);
                            }
                            Err(error) => {
                                failure_reason.get_or_insert((
                                    REASON_ORIGIN_ERROR,
                                    format!(
                                        "Peer {} failed while pinning {:?}: {error}",
                                        owner.0, blob_key
                                    ),
                                ));
                                continue;
                            }
                        }
                    };

                    for (&page, result) in chunk.iter().zip(results) {
                        match result {
                            PageResult::Resident | PageResult::Admitted => {
                                blobs[idx].set_pinned(page, true);
                            }
                            PageResult::Deferred { retry_after_ms } => {
                                saw_deferred = true;
                                let wait = Duration::from_millis(u64::from(retry_after_ms).max(1));
                                deferred_wait =
                                    Some(deferred_wait.map_or(wait, |cur| cur.min(wait)));
                            }
                            PageResult::Failed(FailCode::NotFound | FailCode::VersionChanged) => {
                                failure_reason = Some((
                                    REASON_ORIGIN_OBJECT_CHANGED,
                                    format!(
                                        "Object {:?} was deleted or modified in origin since snapshot",
                                        blob_key
                                    ),
                                ));
                            }
                            PageResult::Failed(FailCode::InsufficientCapacity) => {
                                if failure_reason
                                    .as_ref()
                                    .is_none_or(|(r, _)| *r != REASON_ORIGIN_OBJECT_CHANGED)
                                {
                                    failure_reason = Some((
                                        REASON_INSUFFICIENT_CAPACITY,
                                        format!(
                                            "Node {} has insufficient pin capacity for {:?}",
                                            owner.0, blob_key
                                        ),
                                    ));
                                }
                            }
                            PageResult::Failed(code) => {
                                failure_reason.get_or_insert((
                                    REASON_ORIGIN_ERROR,
                                    format!(
                                        "Failed to pin {:?} page {} on {}: {:?}",
                                        blob_key, page, owner.0, code
                                    ),
                                ));
                            }
                        }
                    }

                    self.maybe_report_progress(&def.id, objects, total_bytes, &blobs, page_size);
                }
            }
        }

        let resident_bytes = blobs.iter().fold(0u64, |acc, b| {
            acc.saturating_add(b.resident_bytes(page_size))
        });
        let all_pinned = blobs.iter().all(SnapshotObject::all_pinned);
        let now = self.reactor.ctx().now();

        let mut state = self.state.borrow_mut();
        let current_membership_version = state.membership_version;
        let Some(job) = state.jobs.get_mut(&def.id) else {
            return Ok(());
        };
        if job.definition.generation != def.generation {
            return Ok(());
        };
        if current_membership_version != Some(membership.version) {
            for blob in &mut blobs {
                blob.clear_all_pinned();
            }
            job.stage = Stage::Filling {
                objects,
                total_bytes,
                blobs,
            };
            job.retry_at = None;
            return Ok(());
        }

        if all_pinned {
            job.failures = 0;
            job.retry_at = None;
            job.stage = Stage::Resident {
                objects,
                total_bytes,
                blobs,
                needs_verify: false,
            };
            if job.update_status(
                objects,
                total_bytes,
                total_bytes,
                true,
                REASON_RESIDENT,
                "All matched objects are resident and pinned in cache".into(),
            ) {
                state.dirty_report = true;
            }
            return Ok(());
        }

        job.stage = Stage::Filling {
            objects,
            total_bytes,
            blobs,
        };
        if let Some((reason, message)) = failure_reason {
            let delay = error_backoff(job.failures);
            job.failures = job.failures.saturating_add(1);
            job.retry_at = Some(now + delay);
            if job.update_status(objects, total_bytes, resident_bytes, false, reason, message) {
                state.dirty_report = true;
            }
        } else if saw_deferred {
            job.retry_at = Some(now + deferred_wait.unwrap_or(DEFERRED_BACKOFF));
            if job.update_status(
                objects,
                total_bytes,
                resident_bytes,
                false,
                REASON_FILLING,
                "Filling and pinning matched objects in cache".into(),
            ) {
                state.dirty_report = true;
            }
        } else {
            job.retry_at = Some(now + DEFERRED_BACKOFF);
        }
        Ok(())
    }

    fn maybe_report_progress(
        &self,
        id: &PrefillId,
        objects: u64,
        total_bytes: u64,
        blobs: &[SnapshotObject],
        page_size: PageSize,
    ) {
        let now = self.reactor.ctx().now();
        let resident_bytes = blobs.iter().fold(0u64, |acc, b| {
            acc.saturating_add(b.resident_bytes(page_size))
        });
        let mut state = self.state.borrow_mut();
        let Some(job) = state.jobs.get_mut(id) else {
            return;
        };
        if i64::try_from(resident_bytes).unwrap_or(i64::MAX) <= job.status.resident_bytes {
            return;
        }
        if job
            .last_progress_report
            .is_some_and(|prev| now.saturating_duration_since(prev) < PROGRESS_REPORT_INTERVAL)
        {
            return;
        }
        job.last_progress_report = Some(now);
        if job.update_status(
            objects,
            total_bytes,
            resident_bytes,
            false,
            REASON_FILLING,
            "Filling and pinning matched objects in cache".into(),
        ) {
            state.dirty_report = true;
        }
    }
}

fn error_backoff(failures: u32) -> Duration {
    let shift = failures.min(4);
    (INITIAL_ERROR_BACKOFF * (1u32 << shift)).min(MAX_ERROR_BACKOFF)
}
