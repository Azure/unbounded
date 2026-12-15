//! Per-worker checkpoint images and alternating two-generation publication.
//!
//! Images are taken while the worker keeps writing and reusing segments, so
//! they are hints, not consistent cuts. Write/rename provides no fsync
//! durability.

use super::Decoder;
use super::page_table::IndexSnapshot;
use super::page_table::IndexedPage;
use super::page_table::PageTable;
use super::page_table::RecordLocation;
use crate::error::Error;
use crate::error::Operation;
use crate::error::Result;
use crate::model::CacheKey;
use crate::model::ObjectId;
use crate::model::ObjectVersion;
use crate::model::PageId;
use crate::model::PageNumber;
use crate::model::StrongEtag;
use crate::model::VersionMetadata;
use crate::model::WorkerId;
use crate::runtime::FixedHash;
use indexmap::IndexMap;
use indexmap::IndexSet;
use page_alloc::Alignment;
use page_alloc::Extent;
use page_alloc::Generation;
use page_alloc::SegmentId;
use page_alloc::SegmentSnapshot;
use page_alloc::SegmentState;
use page_alloc::Segments;
use racer_io::exec::yield_now;
use racer_io::fs::prelude::*;
use racer_wire::control::CacheId;
use racer_wire::control::ClusterId;
use racer_wire::control::KeyId;
use sha2::Digest;
use sha2::Sha256;
use std::cell::Cell;
use std::cell::RefCell;
use std::path::Path;
use std::path::PathBuf;
use std::rc::Rc;

pub(crate) const CHECKPOINT_NAMES: [&str; 2] = ["checkpoint.0", "checkpoint.1"];
const SLOTS: racer_io::fs::checkpoint::Slots<HEADER_BYTES> = racer_io::fs::checkpoint::Slots {
    names: CHECKPOINT_NAMES,
    minimum_bytes: HEADER_BYTES + CLUSTER_BYTES + 4 + DIGEST_BYTES,
    maximum_bytes: MAX_CHECKPOINT_BYTES,
};

/// Publication scratch bound per write submission.
const PUBLISH_CHUNK: std::num::NonZeroUsize = std::num::NonZeroUsize::new(16384).unwrap();

/// One worker's checkpoints. Each worker writes its own image into its own
/// directory while writes and segment reuse continue: an image is not a
/// consistent cut. [`ShardImage::retain_consistent`] drops entries its own
/// segment table does not cover, and reads re-check every record's page,
/// generation, and AEAD tag, so an entry made stale after the image was
/// taken is a miss, never wrong data.
pub struct Checkpointer {
    directory: PathBuf,
    index: Rc<PageTable>,
    segments: Rc<Segments>,
    geometry: Cell<Option<CheckpointGeometry>>,
    writer: RefCell<std::rc::Weak<super::StoreWriter>>,
}

impl Checkpointer {
    pub fn new(directory: PathBuf, index: Rc<PageTable>, segments: Rc<Segments>) -> Self {
        Self {
            directory,
            index,
            segments,
            geometry: Cell::new(None),
            writer: RefCell::new(std::rc::Weak::new()),
        }
    }

    pub(super) fn bind_writer(&self, writer: &Rc<super::StoreWriter>) {
        *self.writer.borrow_mut() = Rc::downgrade(writer);
    }

    pub fn geometry(&self) -> Result<CheckpointGeometry> {
        self.geometry.get().ok_or(Error::InvalidConfiguration)
    }

    /// Create and validate this worker's checkpoint directory and its parent.
    pub async fn prepare_directory(
        &self,
        reactor: &crate::runtime::Reactor,
        scope: &crate::runtime::RequestScope,
    ) -> Result<()> {
        if let Some(parent) = self.directory.parent() {
            reactor.file_directory(parent, true, 4096, scope).await?;
        }
        reactor
            .file_directory(&self.directory, true, 4096, scope)
            .await?;
        Ok(())
    }

    /// Call after slab opening discovers actual geometry, before taking snapshots.
    pub fn configure_geometry(&self, geometry: CheckpointGeometry) -> Result<()> {
        geometry.validate_live(&self.segments)?;
        self.geometry.set(Some(geometry));
        Ok(())
    }

    /// Combined mutation generation of the index and segment table. Equal
    /// values mean an equal image.
    pub fn generation(&self) -> u64 {
        // Both counters only grow, so their sum changes whenever either does.
        self.index
            .generation()
            .wrapping_add(self.segments.generation())
    }

    /// Copy this worker's image in one turn, for tests.
    #[cfg(any(test, feature = "dst"))]
    pub fn snapshot_shard(&self) -> Operation<'_, ShardImage> {
        Box::pin(async move {
            let geometry = self.geometry.get().ok_or(Error::InvalidConfiguration)?;
            let segments = self.segments.snapshot();
            let mut image = ShardImage {
                worker: self.index.worker(),
                geometry,
                index: self.index.snapshot()?,
                segments,
            };
            image.retain_consistent()?;
            image.validate()?;
            Ok(image)
        })
    }

    /// Copy at most 128 retained mappings per reactor turn and reject budget
    /// pressure before retaining the next batch. Writes and segment reuse
    /// continue meanwhile; the copy keeps only entries its segment table,
    /// taken first, covers. No payload is read or fsynced.
    pub fn snapshot_incremental(self: &Rc<Self>, budget: usize) -> Operation<'static, ShardImage> {
        let owner = self.clone();
        Box::pin(async move {
            let geometry = owner.geometry.get().ok_or(Error::InvalidConfiguration)?;
            let segment_bytes = snapshot_base_bytes(owner.segments.count())?;
            let mut remaining = budget.checked_sub(segment_bytes).ok_or(Error::Overloaded)?;
            owner.index.preflight_snapshot(&mut remaining)?;
            remaining = budget - segment_bytes;
            let metadata = owner.index.snapshot_metadata_budgeted(&mut remaining)?;
            let segments = owner.segments.snapshot();
            let mut entries = Vec::new();
            let mut cursor = 0;
            loop {
                let (next, batch) =
                    owner
                        .index
                        .snapshot_pages_budgeted(cursor, 128, &mut remaining)?;
                let finished = batch.len() < 128;
                entries.extend(batch);
                if finished {
                    break;
                }
                cursor = next;
                yield_now().await;
            }
            let mut image = ShardImage {
                worker: owner.index.worker(),
                geometry,
                index: super::page_table::IndexSnapshot { entries, metadata },
                segments,
            };
            image.retain_consistent()?;
            Ok(image)
        })
    }

    /// Publish `shards` as the successor of the newest valid image in this
    /// worker's directory, for tests.
    #[cfg(test)]
    pub fn publish(
        &self,
        env: &racer_io::Env,
        cluster: ClusterId,
        shards: Vec<ShardImage>,
    ) -> Operation<'_, ()> {
        let directory = self.directory.clone();
        let result = block_on_io(env, |reactor, ctx| async move {
            publish_next(&reactor, &ctx, &directory, cluster, shards).await
        });
        Box::pin(async move { result })
    }

    /// Periodic disposable hints. The owning worker serializes sequences. No
    /// fsync is issued.
    #[allow(clippy::too_many_arguments)]
    pub fn publish_async(
        &self,
        cluster: ClusterId,
        shards: Vec<ShardImage>,
        reactor: Rc<crate::runtime::Reactor>,
        scope: crate::runtime::RequestScope,
        sequence: u64,
        slot: usize,
        budget: usize,
    ) -> Result<Operation<'static, ()>> {
        let publish = self.publish_changed_async(
            cluster, shards, reactor, scope, sequence, slot, budget, None,
        )?;
        Ok(Box::pin(async move { publish.await.map(drop) }))
    }

    /// [`Self::publish_async`] that skips all I/O when the encoded cut, ignoring
    /// its sequence, matches `previous`. Resolves to the cut's [`fingerprint`]
    /// when written and `None` when skipped, so an idle node does not rewrite
    /// an identical checkpoint every period.
    #[allow(clippy::too_many_arguments)]
    pub fn publish_changed_async(
        &self,
        cluster: ClusterId,
        shards: Vec<ShardImage>,
        reactor: Rc<crate::runtime::Reactor>,
        scope: crate::runtime::RequestScope,
        sequence: u64,
        slot: usize,
        budget: usize,
        previous: Option<[u8; DIGEST_BYTES]>,
    ) -> Result<Operation<'static, Option<[u8; DIGEST_BYTES]>>> {
        // Bound simultaneous decoded image, encoding and submission scratch.
        let estimated = snapshot_image_bytes(&shards)?;
        if estimated > budget / 2 {
            return Err(Error::Overloaded);
        }
        let directory = self.directory.clone();
        let metrics = self
            .writer
            .borrow()
            .upgrade()
            .map(|writer| writer.metrics.clone());
        // A real helper thread finishes at a wall time the simulator cannot
        // schedule, so simulation encodes inline to keep replays deterministic.
        let offload = !reactor.ctx().is_simulated();
        Ok(Box::pin(async move {
            let image = CheckpointImage {
                version: CHECKPOINT_VERSION,
                page_size: shards_page_size(&shards)?,
                cluster,
                sequence,
                shards,
            };
            // Validation and encoding of a large cut is seconds of CPU. Run it
            // on a helper thread so this reactor keeps serving I/O meanwhile.
            let encoded = if offload {
                encode_offloaded(image, budget).await
            } else {
                encode_inline(&image, budget)
            };
            if let Some(metrics) = &metrics {
                metrics.record(
                    crate::telemetry::Event::CheckpointEncodeNs,
                    u64::try_from(encoded.elapsed.as_nanos()).unwrap_or(u64::MAX),
                );
                metrics.record(crate::telemetry::Event::CheckpointEncodeCount, 1);
            }
            let (bytes, current) = encoded.result?;
            if previous == Some(current) {
                return Ok(None);
            }
            reactor
                .run(
                    &scope,
                    None,
                    racer_io::scoped::SubmissionKind::OtherIo,
                    move |io, ctx| {
                        let (io, ctx) = (io.clone(), ctx.clone());
                        async move {
                            Ok::<_, racer_io::Error>(
                                SLOTS
                                    .publish(&io, &directory, slot, &bytes, PUBLISH_CHUNK, &ctx)
                                    .await,
                            )
                        }
                    },
                )
                .await?
                .map_err(Into::<Error>::into)?;
            Ok(Some(current))
        }))
    }
}

/// Outcome of [`encode_offloaded`], with the CPU wall time it took.
struct Encoded {
    result: Result<(Vec<u8>, [u8; DIGEST_BYTES])>,
    elapsed: std::time::Duration,
    /// Name of the thread that encoded, so tests can prove the offload.
    #[cfg(test)]
    thread: Option<String>,
}

/// Validate, encode, budget-check, and fingerprint `image`.
fn encode_checked(image: &CheckpointImage, budget: usize) -> Result<(Vec<u8>, [u8; DIGEST_BYTES])> {
    let bytes = encode(image)?;
    // Never replace a slot with a cut recovery would reject: the reader caps
    // the file and charges decoded memory against the same budget, so check
    // both before touching either slot.
    publishable(&bytes, budget)?;
    let current = fingerprint(&bytes)?;
    Ok((bytes, current))
}

/// Run [`encode_checked`] on the calling thread.
fn encode_inline(image: &CheckpointImage, budget: usize) -> Encoded {
    let start = std::time::Instant::now();
    let result = encode_checked(image, budget);
    Encoded {
        result,
        elapsed: start.elapsed(),
        #[cfg(test)]
        thread: std::thread::current().name().map(Into::into),
    }
}

/// Run [`encode_checked`] on the shared job thread and await its result
/// without blocking the calling reactor. Falls back to encoding inline only
/// when the job thread cannot start.
async fn encode_offloaded(image: CheckpointImage, budget: usize) -> Encoded {
    let (sender, receiver) = futures::channel::oneshot::channel();
    let image = std::sync::Arc::new(image);
    let shared = image.clone();
    let submitted = racer_io::xthread::job::submit(Box::new(move || {
        let start = std::time::Instant::now();
        let result = encode_checked(&shared, budget);
        // Free the image here, not on the reactor.
        drop(shared);
        let _ = sender.send(Encoded {
            result,
            elapsed: start.elapsed(),
            #[cfg(test)]
            thread: std::thread::current().name().map(Into::into),
        });
    }));
    if let Err(job) = submitted {
        drop(job);
        return encode_inline(&image, budget);
    }
    drop(image);
    receiver.await.unwrap_or(Encoded {
        result: Err(Error::Unavailable),
        elapsed: std::time::Duration::ZERO,
        #[cfg(test)]
        thread: None,
    })
}

/// Sequence-independent digest of an encoded checkpoint: SHA-256 over the
/// header without its sequence field, and the body without its trailing digest.
/// Two cuts with equal fingerprints recover identically.
pub(crate) fn fingerprint(bytes: &[u8]) -> Result<[u8; DIGEST_BYTES]> {
    if bytes.len() < HEADER_BYTES + DIGEST_BYTES {
        return Err(Error::CorruptRecord);
    }
    let mut hasher = Sha256::new();
    hasher.update(&bytes[..16]);
    hasher.update(&bytes[24..bytes.len() - DIGEST_BYTES]);
    Ok(hasher.finalize().into())
}

pub(super) fn snapshot_entry_bytes(metadata: &VersionMetadata) -> usize {
    PAGE_ENTRY_BYTES + descriptor_string_bytes(metadata)
}

pub(super) fn snapshot_pin_bytes(uid: &str) -> usize {
    PIN_BYTES + uid.len()
}

pub(super) fn snapshot_metadata_bytes(metadata: &VersionMetadata) -> usize {
    DESCRIPTOR_BYTES + descriptor_string_bytes(metadata)
}

fn descriptor_string_bytes(metadata: &VersionMetadata) -> usize {
    // Encoder::descriptor writes each string once. Its three u32 length
    // prefixes are already included in DESCRIPTOR_BYTES and PAGE_ENTRY_BYTES.
    metadata.version.object.cache.0.len()
        + metadata.version.etag.as_bytes().len()
        + metadata
            .content_type
            .as_ref()
            .map_or(0, |mime| mime.as_bytes().len())
}

pub(super) fn snapshot_base_bytes(segments: usize) -> Result<usize> {
    segments
        .checked_mul(SEGMENT_BYTES)
        .and_then(|n| n.checked_add(SHARD_BYTES))
        .ok_or(Error::Overloaded)
}

fn snapshot_image_bytes(shards: &[ShardImage]) -> Result<usize> {
    let mut total = HEADER_BYTES + CLUSTER_BYTES + 4 + DIGEST_BYTES;
    for shard in shards {
        total = total.checked_add(SHARD_BYTES).ok_or(Error::Overloaded)?;
        total = shard
            .segments
            .len()
            .checked_mul(SEGMENT_BYTES)
            .and_then(|n| n.checked_add(total))
            .ok_or(Error::Overloaded)?;
        for (_, entry) in &shard.index.entries {
            total = total
                .checked_add(snapshot_entry_bytes(&entry.metadata))
                .ok_or(Error::Overloaded)?;
            for (uid, _) in &entry.pins {
                total = total
                    .checked_add(snapshot_pin_bytes(uid))
                    .ok_or(Error::Overloaded)?;
            }
        }
        for metadata in &shard.index.metadata {
            total = total
                .checked_add(snapshot_metadata_bytes(metadata))
                .ok_or(Error::Overloaded)?;
        }
    }
    Ok(total)
}

/// Newest-valid checkpoint selection with empty-cache fallback and no payload scan.
/// Recovery seals open segments and clears freshness. Checkpoints have no fsync
/// guarantee; record validation and AEAD convert stale payload references to misses.
pub struct Recovery {
    #[cfg(test)]
    directory: PathBuf,
    index: Rc<PageTable>,
    segments: Rc<Segments>,
    geometry: Cell<Option<CheckpointGeometry>>,
}

impl Recovery {
    /// Filter disposable checkpoint state before installation. Standalone metadata
    /// has no key ID, so it requires both a current cache UID and an active page key.
    pub fn filter_available(
        image: &mut CheckpointImage,
        mut metadata_available: impl FnMut(&racer_wire::control::CacheId) -> bool,
        mut available: impl FnMut(&racer_wire::control::CacheId, KeyId) -> bool,
    ) {
        for shard in &mut image.shards {
            shard
                .index
                .entries
                .retain(|(page, entry)| available(&page.version.object.cache, entry.key_id));
            shard
                .index
                .metadata
                .retain(|m| metadata_available(&m.version.object.cache));
        }
    }
    pub fn new(_directory: PathBuf, index: Rc<PageTable>, segments: Rc<Segments>) -> Self {
        Self {
            #[cfg(test)]
            directory: _directory,
            index,
            segments,
            geometry: Cell::new(None),
        }
    }

    /// Configure actual opened slab geometry before installation. No I/O is done.
    pub fn configure_geometry(&self, geometry: CheckpointGeometry) -> Result<()> {
        geometry.validate_live(&self.segments)?;
        self.geometry.set(Some(geometry));
        Ok(())
    }

    /// Before admission, install one validated cut into this worker. None resets
    /// its index and allocation table; no slab is scanned or zeroed.
    pub fn install_shard(&self, image: Option<ShardImage>) -> Operation<'_, ()> {
        Box::pin(async move {
            let geometry = self.geometry.get().ok_or(Error::InvalidConfiguration)?;
            let image = match image {
                Some(image) => image,
                None => {
                    let empty = Segments::from_geometry(geometry.allocation_geometry()?)?;
                    ShardImage {
                        worker: self.index.worker(),
                        geometry,
                        index: IndexSnapshot {
                            entries: vec![],
                            metadata: vec![],
                        },
                        segments: empty.snapshot(),
                    }
                }
            };
            if image.worker != self.index.worker() || image.geometry != geometry {
                return Err(Error::CorruptRecord);
            }
            image.validate()?;
            self.segments.validate_restore(&image.segments)?;
            self.index.validate_snapshot(&image.index)?;
            // Keep the preflight even though restore validates again: a leased
            // table must reject the image before the index is mutated.
            // Index::restore checks its own standalone metadata capacity before
            // mutation. There is no await between validation and these installs.
            self.index.restore(image.index)?;
            self.segments.restore(image.segments)?;
            Ok(())
        })
    }
}

/// Probe only fixed-size headers, then decode one slot at a time, newest first.
/// Callers must discard a rejected image before advancing. An inaccessible storage
/// directory is fatal; individual checkpoint files are disposable hints. Slab
/// opening/validation remains independently fatal during Store::open.
pub(crate) async fn candidates(
    reactor: &racer_io::Reactor,
    directory: &Path,
    budget: usize,
    ctx: &racer_io::OpCtx,
) -> Result<Candidates> {
    let mut found = SLOTS
        .candidates(
            reactor,
            directory,
            budget,
            |header| sequence_hint(header).map_err(|_| racer_io::Error::InvalidInput),
            |bytes, budget| {
                decode_with_budget(bytes, budget).map_err(|_| racer_io::Error::InvalidInput)
            },
            ctx,
        )
        .await
        .map_err(|e| {
            eprintln!("racer: checkpoint storage directory unavailable: {e}");
            Error::Io
        })?;
    report_skipped(&mut found);
    Ok(found)
}

/// Decode the newest remaining image, reporting slots skipped on the way.
pub(crate) async fn next_candidate(
    found: &mut Candidates,
    reactor: &racer_io::Reactor,
    ctx: &racer_io::OpCtx,
) -> Option<(usize, CheckpointImage)> {
    let next = found.next(reactor, ctx).await;
    report_skipped(found);
    next
}

fn report_skipped(found: &mut Candidates) {
    for (slot, error) in found.skipped.drain(..) {
        eprintln!("racer: skipping checkpoint slot {slot}: {error}");
    }
}

pub(crate) type Candidates = racer_io::fs::checkpoint::Candidates<CheckpointImage, HEADER_BYTES>;

/// Publish `shards` as the successor of the newest valid image, into the
/// opposite slot.
#[cfg(test)]
async fn publish_next(
    reactor: &racer_io::Reactor,
    ctx: &racer_io::OpCtx,
    directory: &Path,
    cluster: ClusterId,
    shards: Vec<ShardImage>,
) -> Result<()> {
    let mut found = candidates(reactor, directory, MAX_CHECKPOINT_BYTES, ctx).await?;
    let newest = next_candidate(&mut found, reactor, ctx)
        .await
        .map(|(slot, image)| (slot, image.sequence));
    drop(found);
    // Replace the slot opposite the newest valid image, including after a
    // torn newer publication. The surviving valid generation stays intact.
    let (slot, sequence) = SLOTS.next_publication(newest).ok_or(Error::Unavailable)?;
    let bytes = encode(&CheckpointImage {
        version: CHECKPOINT_VERSION,
        page_size: shards_page_size(&shards)?,
        cluster,
        sequence,
        shards,
    })?;
    SLOTS
        .publish(reactor, directory, slot, &bytes, PUBLISH_CHUNK, ctx)
        .await
        .map_err(|_| Error::Io)
}

/// Run `make` on a private reactor for the current test environment's driver.
#[cfg(any(test, feature = "dst"))]
pub(crate) fn block_on_io<T: 'static, F: std::future::Future<Output = T> + 'static>(
    env: &racer_io::Env,
    make: impl FnOnce(racer_io::Reactor, racer_io::OpCtx) -> F,
) -> T {
    let env = env.clone();
    let ctx = if env.driver.sim_os().is_none() && env.ctx.is_simulated() {
        racer_io::WorkerCtx::host()
    } else {
        env.ctx.clone()
    };
    let reactor =
        racer_io::Reactor::new(env.driver.clone(), racer_io::ring::Config::new(64), ctx).unwrap();
    let executor = racer_io::exec::LocalExecutor::new(Some(reactor.wake_handle()));
    executor
        .block_on(&reactor, make(reactor.clone(), racer_io::OpCtx::none()))
        .unwrap()
}

#[cfg(any(test, feature = "dst"))]
pub(crate) fn read_candidates(
    env: &racer_io::Env,
    directory: &Path,
) -> Result<Vec<(usize, CheckpointImage)>> {
    read_candidates_with_budget(env, directory, MAX_CHECKPOINT_BYTES).map(Iterator::collect)
}

/// Decode every valid slot newest first on a private test reactor.
#[cfg(any(test, feature = "dst"))]
pub(crate) fn read_candidates_with_budget(
    env: &racer_io::Env,
    directory: &Path,
    budget: usize,
) -> Result<std::vec::IntoIter<(usize, CheckpointImage)>> {
    let directory = directory.to_path_buf();
    block_on_io(env, move |reactor, ctx| async move {
        let mut found = candidates(&reactor, &directory, budget, &ctx).await?;
        let mut images = Vec::new();
        while let Some(image) = next_candidate(&mut found, &reactor, &ctx).await {
            images.push(image);
        }
        Ok(images.into_iter())
    })
}

// Bounded, versioned binary checkpoints. SHA-256 covers the header and body.
// Integers are little-endian: magic[8], version:u32, flags:u32, sequence:u64,
// total_bytes:u64, cluster[36], shard_count:u32, then shards and digest[32]. Each shard is
// worker:u16, six geometry u64s, counted segments, counted page entries, and counted standalone
// descriptors. Counts and string lengths are u32. A descriptor is cache UTF-8
// string, key[32], quoted ETag string, length:u64, and a counted ASCII MIME
// string where zero length means absent. A segment is id:u64, generation:u64,
// state:u8, used_bytes:u64, and a counted legacy hold-deadline list that must
// be empty. A page entry is its descriptor,
// page:u64, key_id[16], segment:u64, generation:u64, offset:u64,
// disk_length:u32, pin_count:u32, then (UID string, sequence:u64) in UID order.
// Extent lengths are capped at 1 GiB, so the upper word of the old u64 length
// is always zero: old images decode as unpinned and unpinned bytes are unchanged.
// Encoder ordering is canonical by worker, segment, and full version/page
// identity. No freshness or payload bytes are serialized.
// cluster is the canonical lowercase cluster UUID. Cache IDs survive a cluster
// change, and key IDs only add a random 32-bit suffix to a generation that
// restarts at 1, so they can repeat across clusters. Recovery skips a cut
// from another cluster. Checkpoints with any other version or cluster are
// discarded as disposable cache hints. Version 5 files hold one worker's image
// each, taken while that worker keeps writing.
pub const CHECKPOINT_VERSION: u32 = 5;
const CLUSTER_BYTES: usize = 36;
/// Largest encoded checkpoint file. Recovery additionally bounds decoded memory
/// by the configured budget, so this only guards the read buffer allocation and
/// must admit any cut [`checkpoint_budget`] can size for large raw devices.
pub const MAX_CHECKPOINT_BYTES: usize = 2 * 1024 * 1024 * 1024;
const MAGIC: &[u8; 8] = b"RACERCP\0";
const HEADER_BYTES: usize = 32;
pub(super) const DIGEST_BYTES: usize = 32;
const MAX_SHARDS: usize = 4096;
const MAX_ITEMS: usize = 1_000_000;
const MAX_STRING_BYTES: usize = 8192;

// Shared with decode_with_budget/recovery_memory input.count calls for shards,
// segments, page entries, standalone descriptors, and the legacy hold list.
const SHARD_BYTES: usize = 66; // worker + geometry + four u32 counts.
const SEGMENT_BYTES: usize = 25; // id + generation + state + used.
/// Entry index + remaining hold nanoseconds in the legacy hold list.
pub(super) const HELD_RECORD_BYTES: usize = 12;
const DESCRIPTOR_BYTES: usize = 52; // key + length + three u32 string lengths.
const PAGE_ENTRY_BYTES: usize = DESCRIPTOR_BYTES + PAGE_FIELD_BYTES;
const PAGE_FIELD_BYTES: usize = 56; // page + key ID + segment + generation + offset + length + pin count.
const PIN_BYTES: usize = 12; // UID length + sequence.

/// Persist allocation geometry so a valid checksum cannot hide incompatible slabs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CheckpointGeometry {
    pub slab_bytes: u64,
    pub segment_bytes: u64,
    pub segment_count: u64,
    pub memory_alignment: u64,
    pub offset_alignment: u64,
    pub length_alignment: u64,
}

impl From<page_alloc::SegmentGeometry> for CheckpointGeometry {
    fn from(geometry: page_alloc::SegmentGeometry) -> Self {
        let alignment = geometry.alignment();
        Self {
            slab_bytes: geometry.slab_bytes(),
            segment_bytes: geometry.segment_bytes(),
            segment_count: geometry.segment_count(),
            memory_alignment: alignment.memory() as u64,
            offset_alignment: alignment.offset(),
            length_alignment: alignment.length() as u64,
        }
    }
}

impl CheckpointGeometry {
    /// Full-page capacity at actual direct-I/O alignment, conservatively allowing
    /// the largest supported record header. Short records can use tail space.
    /// Pages are counted at the largest page size because storage opens before
    /// the cluster page size is published, so this is a lower bound when the
    /// published page size is smaller.
    pub fn payload_capacity(&self, reserve: usize, page_entries: usize) -> Result<(u64, u64)> {
        let record = self
            .alignment()?
            .extent(
                0,
                crate::model::PAGE_BYTES as usize + 16 + super::MAX_HEADER_BYTES,
            )?
            .length() as u64;
        let pages = self.segment_bytes / record;
        let usable = self.segment_count.saturating_sub(reserve as u64);
        Ok((
            (usable * pages).min(page_entries as u64) * crate::model::PAGE_BYTES,
            usable * (self.segment_bytes - pages * record),
        ))
    }
    pub fn new(
        slab_bytes: u64,
        segment_bytes: u64,
        segment_count: u64,
        alignment: Alignment,
    ) -> Result<Self> {
        let geometry = Self {
            slab_bytes,
            segment_bytes,
            segment_count,
            memory_alignment: alignment.memory() as u64,
            offset_alignment: alignment.offset(),
            length_alignment: alignment.length() as u64,
        };
        geometry.validate()?;
        Ok(geometry)
    }
    pub fn alignment(&self) -> Result<Alignment> {
        Alignment::new(
            usize::try_from(self.memory_alignment).map_err(|_| Error::CorruptRecord)?,
            self.offset_alignment,
            usize::try_from(self.length_alignment).map_err(|_| Error::CorruptRecord)?,
        )
        .map_err(|_| Error::CorruptRecord)
    }
    pub fn validate(&self) -> Result<()> {
        self.allocation_geometry()?;
        Ok(())
    }
    fn allocation_geometry(&self) -> Result<page_alloc::SegmentGeometry> {
        let alignment = self.alignment()?;
        if self.segment_count > MAX_ITEMS as u64 {
            return Err(Error::CorruptRecord);
        }
        page_alloc::SegmentGeometry::new(
            self.slab_bytes,
            self.segment_bytes,
            self.segment_count,
            alignment,
        )
        .map_err(|_| Error::CorruptRecord)
    }
    pub fn matches_alignment(&self, alignment: Alignment) -> bool {
        self.memory_alignment == alignment.memory() as u64
            && self.offset_alignment == alignment.offset()
            && self.length_alignment == alignment.length() as u64
    }
    pub(crate) fn validate_live(&self, segments: &Segments) -> Result<()> {
        if segments.geometry() != Some(self.allocation_geometry()?) {
            return Err(Error::InvalidConfiguration);
        }
        Ok(())
    }
}

pub struct ShardImage {
    pub worker: WorkerId,
    pub geometry: CheckpointGeometry,
    pub index: IndexSnapshot,
    pub segments: Vec<SegmentSnapshot>,
}
impl ShardImage {
    /// Drop page entries this image's own segment table does not cover:
    /// entries of free or recycled segments, entries past a segment's used
    /// bytes, repeated pages, and extents overlapping an earlier entry. An
    /// image taken while writes continue then validates, and every dropped
    /// entry is simply a cache miss after recovery.
    pub fn retain_consistent(&mut self) -> Result<()> {
        let segments = Segments::from_geometry(self.geometry.allocation_geometry()?)
            .map_err(|_| Error::CorruptRecord)?;
        segments
            .restore(self.segments.clone())
            .map_err(|_| Error::CorruptRecord)?;
        let mut pages = IndexSet::<_, FixedHash>::default();
        let mut extents = std::collections::BTreeMap::<u64, u64>::new();
        self.index.entries.retain(|(page, entry)| {
            let extent = entry.location.extent;
            let Some(end) = extent.offset().checked_add(extent.length() as u64) else {
                return false;
            };
            let covered = segments
                .validate(entry.location.segment, entry.location.generation, &extent)
                .is_ok();
            let overlaps = extents
                .range(..end)
                .next_back()
                .is_some_and(|(_, previous_end)| *previous_end > extent.offset());
            if !covered || overlaps || !pages.insert(page.clone()) {
                return false;
            }
            extents.insert(extent.offset(), end);
            true
        });
        Ok(())
    }

    /// Validate against an isolated allocation table, without touching live state.
    pub fn validate(&self) -> Result<()> {
        self.geometry.validate()?;
        self.index.validate_metadata()?;
        if self.segments.len() > MAX_ITEMS
            || self.segments.len() as u64 != self.geometry.segment_count
            || self.index.entries.len() > MAX_ITEMS
            || self.index.metadata.len() > MAX_ITEMS
        {
            return Err(Error::CorruptRecord);
        }
        let segments = Segments::from_geometry(self.geometry.allocation_geometry()?)
            .map_err(|_| Error::CorruptRecord)?;
        // Restoring the isolated table seals open segments, exactly as recovery does.
        segments
            .restore(self.segments.clone())
            .map_err(|_| Error::CorruptRecord)?;
        let mut pages = IndexSet::<_, FixedHash>::default();
        let mut versions = IndexSet::<_, FixedHash>::default();
        let mut extents = Vec::with_capacity(self.index.entries.len());
        for metadata in &self.index.metadata {
            validate_descriptor(metadata)?;
            if !versions.insert(&metadata.version) {
                return Err(Error::CorruptRecord);
            }
        }
        for (page, entry) in &self.index.entries {
            validate_descriptor(&entry.metadata)?;
            if entry.pins.len() > MAX_ITEMS
                || entry
                    .pins
                    .iter()
                    .any(|(uid, _)| uid.is_empty() || uid.len() > MAX_STRING_BYTES)
                || entry.pins.windows(2).any(|pair| pair[0].0 >= pair[1].0)
            {
                return Err(Error::CorruptRecord);
            }
            if !pages.insert(page) {
                return Err(Error::CorruptRecord);
            }
            segments
                .validate(
                    entry.location.segment,
                    entry.location.generation,
                    &entry.location.extent,
                )
                .map_err(|_| Error::CorruptRecord)?;
            let extent = entry.location.extent;
            extents.push((
                extent.offset(),
                extent
                    .offset()
                    .checked_add(extent.length() as u64)
                    .ok_or(Error::CorruptRecord)?,
            ));
        }
        extents.sort_unstable();
        if extents.windows(2).any(|pair| pair[0].1 > pair[1].0) {
            return Err(Error::CorruptRecord);
        }
        Ok(())
    }
}

pub struct CheckpointImage {
    pub version: u32,
    /// Page size every entry was cut at. Recovery under another
    /// published page size discards the image and starts cold.
    pub page_size: racer_wire::object::PageSize,
    /// Cluster UID that owns the keys named by page entries.
    pub cluster: ClusterId,
    pub sequence: u64,
    pub shards: Vec<ShardImage>,
}

/// Shared canonical cluster UID for checkpoint fixtures.
#[cfg(test)]
pub(crate) fn test_cluster() -> ClusterId {
    ClusterId(crate::test_support::security::CLUSTER.into())
}

pub fn encode(image: &CheckpointImage) -> Result<Vec<u8>> {
    let mut encode = Box::pin(encode_incremental(image));
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    loop {
        if let std::task::Poll::Ready(result) = std::future::Future::poll(encode.as_mut(), &mut cx)
        {
            return result;
        }
    }
}
pub async fn encode_incremental(image: &CheckpointImage) -> Result<Vec<u8>> {
    validate_image(image)?;
    let mut out = Encoder(Vec::new());
    out.bytes(MAGIC)?;
    out.u32(image.version)?;
    // Every page size is at most 16 MiB, so it fits a u32.
    out.u32(image.page_size.get() as u32)?;
    out.u64(image.sequence)?;
    out.u64(0)?; // Total encoded length, filled before hashing.
    out.bytes(image.cluster.0.as_bytes())?;
    out.count(image.shards.len())?;
    let mut shards: Vec<_> = image.shards.iter().collect();
    shards.sort_by_key(|shard| shard.worker.0);
    for shard in shards {
        out.bytes(&shard.worker.0.to_le_bytes())?;
        let g = shard.geometry;
        for value in [
            g.slab_bytes,
            g.segment_bytes,
            g.segment_count,
            g.memory_alignment,
            g.offset_alignment,
            g.length_alignment,
        ] {
            out.u64(value)?;
        }
        out.count(shard.segments.len())?;
        let mut segments: Vec<_> = shard.segments.iter().collect();
        segments.sort_by_key(|segment| segment.id.0);
        for (i, segment) in segments.into_iter().enumerate() {
            if i % 128 == 0 {
                yield_now().await;
            }
            out.u64(segment.id.0)?;
            out.u64(segment.generation.0)?;
            out.bytes(&[match segment.state {
                SegmentState::Free => 0,
                SegmentState::Open => 1,
                SegmentState::Sealed => 2,
                SegmentState::Evicting => 3,
            }])?;
            out.u64(segment.used_bytes)?;
        }
        out.count(shard.index.entries.len())?;
        let mut entries: Vec<_> = shard.index.entries.iter().collect();
        entries.sort_by(|(a, _), (b, _)| {
            version_key(&a.version)
                .cmp(&version_key(&b.version))
                .then(a.number.0.cmp(&b.number.0))
        });
        for (i, (page, entry)) in entries.into_iter().enumerate() {
            if i % 128 == 0 {
                yield_now().await;
            }
            out.descriptor(&entry.metadata)?;
            out.u64(page.number.0)?;
            out.bytes(&entry.key_id.0)?;
            out.u64(entry.location.segment.0)?;
            out.u64(entry.location.generation.0)?;
            out.u64(entry.location.extent.offset())?;
            out.u32(
                u32::try_from(entry.location.extent.length()).map_err(|_| Error::CorruptRecord)?,
            )?;
            out.count(entry.pins.len())?;
            for (uid, sequence) in &entry.pins {
                out.string(uid.as_bytes())?;
                out.u64(*sequence)?;
            }
        }
        out.count(shard.index.metadata.len())?;
        let mut metadata: Vec<_> = shard.index.metadata.iter().collect();
        metadata.sort_by(|a, b| version_key(&a.version).cmp(&version_key(&b.version)));
        for (i, metadata) in metadata.into_iter().enumerate() {
            if i % 128 == 0 {
                yield_now().await;
            }
            out.descriptor(metadata)?;
        }
        // The legacy hold list is always empty.
        out.count(0)?;
    }
    let length = out
        .0
        .len()
        .checked_add(DIGEST_BYTES)
        .ok_or(Error::CorruptRecord)?;
    out.0[24..32].copy_from_slice(&(length as u64).to_le_bytes());
    let digest = Sha256::digest(&out.0);
    out.0.extend_from_slice(&digest);
    Ok(out.0)
}

/// Reject truncation, trailing data, unknown versions, and malformed allocations.
/// No payload files are read and no live shard is modified by decoding.
pub fn decode(bytes: &[u8]) -> Result<CheckpointImage> {
    decode_with_budget(bytes, MAX_CHECKPOINT_BYTES)
}

/// The budget includes the encoded buffer, decoded vectors/strings and concurrent
/// validation scratch. Preflight walks borrowed bytes only, before any allocation.
/// A downsized budget rejects the disposable cut rather than partially restoring it.
pub fn decode_with_budget(bytes: &[u8], budget: usize) -> Result<CheckpointImage> {
    recovery_memory(bytes, budget)?;
    if bytes.len() < HEADER_BYTES + CLUSTER_BYTES + 4 + DIGEST_BYTES
        || bytes.len() > MAX_CHECKPOINT_BYTES
    {
        return Err(Error::CorruptRecord);
    }
    let (body, digest) = bytes.split_at(bytes.len() - DIGEST_BYTES);
    if &Sha256::digest(body)[..] != digest {
        return Err(Error::CorruptRecord);
    }
    let mut input = Decoder(body);
    if input.take(8)? != MAGIC {
        return Err(Error::CorruptRecord);
    }
    let version = input.u32()?;
    if version != CHECKPOINT_VERSION {
        return Err(Error::CorruptRecord);
    }
    let page_size = racer_wire::object::PageSize::from_wire(u64::from(input.u32()?))
        .map_err(|_| Error::CorruptRecord)?;
    let sequence = input.u64()?;
    if input.u64()? != bytes.len() as u64 {
        return Err(Error::CorruptRecord);
    }
    let cluster = ClusterId(
        std::str::from_utf8(input.take(CLUSTER_BYTES)?)
            .map_err(|_| Error::CorruptRecord)?
            .to_owned(),
    );
    let count = input.count(MAX_SHARDS, SHARD_BYTES)?;
    let mut shards = Vec::with_capacity(count);
    for _ in 0..count {
        let worker = WorkerId(u16::from_le_bytes(input.array()?));
        let geometry = CheckpointGeometry {
            slab_bytes: input.u64()?,
            segment_bytes: input.u64()?,
            segment_count: input.u64()?,
            memory_alignment: input.u64()?,
            offset_alignment: input.u64()?,
            length_alignment: input.u64()?,
        };
        geometry.validate()?;
        let count = input.count(MAX_ITEMS, SEGMENT_BYTES)?;
        let mut segments = Vec::with_capacity(count);
        for _ in 0..count {
            segments.push(SegmentSnapshot {
                id: SegmentId(input.u64()?),
                generation: Generation(input.u64()?),
                state: match input.take(1)?[0] {
                    0 => SegmentState::Free,
                    1 => SegmentState::Open,
                    2 => SegmentState::Sealed,
                    3 => SegmentState::Evicting,
                    _ => return Err(Error::CorruptRecord),
                },
                used_bytes: input.u64()?,
            });
        }
        let count = input.count(MAX_ITEMS, PAGE_ENTRY_BYTES)?;
        let mut entries = Vec::with_capacity(count);
        for _ in 0..count {
            let metadata = input.descriptor()?;
            let page = PageId {
                version: metadata.version.clone(),
                number: PageNumber(input.u64()?),
            };
            let key_id = KeyId(input.array()?);
            let segment = SegmentId(input.u64()?);
            let generation = Generation(input.u64()?);
            let offset = input.u64()?;
            let length = input.u32()? as usize;
            let extent = Extent::new(offset, length)?;
            let count = input.count(MAX_ITEMS, PIN_BYTES)?;
            let mut pins = Vec::with_capacity(count);
            for _ in 0..count {
                let uid = std::str::from_utf8(input.string()?).map_err(|_| Error::CorruptRecord)?;
                pins.push((uid.to_owned(), input.u64()?));
            }
            entries.push((
                page,
                IndexedPage {
                    pins,
                    page_size,
                    metadata,
                    key_id,
                    location: RecordLocation {
                        segment,
                        generation,
                        extent,
                    },
                },
            ));
        }
        let count = input.count(MAX_ITEMS, DESCRIPTOR_BYTES)?;
        let mut metadata = Vec::with_capacity(count);
        for _ in 0..count {
            metadata.push(input.descriptor()?);
        }
        if input.count(MAX_ITEMS, HELD_RECORD_BYTES)? != 0 {
            return Err(Error::CorruptRecord);
        }
        shards.push(ShardImage {
            worker,
            geometry,
            index: IndexSnapshot { entries, metadata },
            segments,
        });
    }
    if !input.0.is_empty() {
        return Err(Error::CorruptRecord);
    }
    let image = CheckpointImage {
        version,
        page_size,
        cluster,
        sequence,
        shards,
    };
    validate_image(&image)?;
    Ok(image)
}

/// Reject a cut that the writer budget or recovery would refuse.
fn publishable(bytes: &[u8], budget: usize) -> Result<()> {
    if bytes.len() > budget / 2 || recovery_memory(bytes, budget).is_err() {
        return Err(Error::Overloaded);
    }
    Ok(())
}

/// Budget that lets periodic cuts of `workers` shards, each with `segments`
/// segment records, `pages` disk page entries and `metadata` catalog entries
/// whose descriptor strings total `strings` bytes, be both written and recovered.
/// Plan for one prefill UUID per page; charge actual overlaps on each cut.
/// Mirrors the writer limits (`budget / (4 * workers)` per shard and
/// `budget / 2` per image) and the [`recovery_memory`] charges, so a cut that
/// fits this budget is never skipped on restart.
pub(crate) fn checkpoint_budget(
    workers: usize,
    segments: usize,
    pages: usize,
    metadata: usize,
    strings: usize,
) -> usize {
    let shard_encoded = SHARD_BYTES
        .saturating_add(segments.saturating_mul(SEGMENT_BYTES))
        .saturating_add(
            pages.saturating_mul(PAGE_ENTRY_BYTES + strings + PIN_BYTES + CLUSTER_BYTES),
        )
        .saturating_add(metadata.saturating_mul(DESCRIPTOR_BYTES + strings));
    let encoded = shard_encoded
        .saturating_mul(workers)
        .saturating_add(HEADER_BYTES + CLUSTER_BYTES + 4 + DIGEST_BYTES);
    let shard_decoded = (std::mem::size_of::<ShardImage>() + 512)
        .saturating_add(segments.saturating_mul(std::mem::size_of::<SegmentSnapshot>() + 512))
        .saturating_add(pages.saturating_mul(
            std::mem::size_of::<(PageId, IndexedPage)>()
                + 512
                + 4 * strings
                + std::mem::size_of::<(String, u64)>()
                + CLUSTER_BYTES,
        ))
        .saturating_add(
            metadata.saturating_mul(std::mem::size_of::<VersionMetadata>() + 512 + 4 * strings),
        );
    let decoded = shard_decoded
        .saturating_mul(workers)
        .saturating_add(encoded)
        .saturating_add(std::mem::size_of::<CheckpointImage>());
    decoded
        .max(encoded.saturating_mul(2))
        .max(shard_encoded.saturating_mul(4).saturating_mul(workers))
}

/// Conservative accounting, not serialized size: per-item scratch covers growing
/// reference hash tables (including old buckets during growth), extent sorting,
/// isolated segment slots, lease Rc allocations and free-tree nodes. String copies
/// include page identity duplication and descriptor parsing during validation.
/// Live restored index storage has its own page/catalog capacities.
pub(super) fn recovery_memory(bytes: &[u8], budget: usize) -> Result<usize> {
    if bytes.len() < HEADER_BYTES + CLUSTER_BYTES + 4 + DIGEST_BYTES
        || bytes.len() > MAX_CHECKPOINT_BYTES
    {
        return Err(Error::CorruptRecord);
    }
    sequence_hint(bytes)?;
    let mut used = bytes.len();
    let mut charge = |count: usize, size: usize| -> Result<()> {
        used = count
            .checked_mul(size)
            .and_then(|n| used.checked_add(n))
            .filter(|n| *n <= budget)
            .ok_or(Error::Overloaded)?;
        Ok(())
    };
    charge(1, std::mem::size_of::<CheckpointImage>())?;
    let mut input = Decoder(&bytes[HEADER_BYTES..bytes.len() - DIGEST_BYTES]);
    input.take(CLUSTER_BYTES)?;
    let shards = input.count(MAX_SHARDS, SHARD_BYTES)?;
    charge(shards, std::mem::size_of::<ShardImage>() + 512)?;
    for _ in 0..shards {
        input.take(2)?;
        input.take(16)?;
        let segment_count = input.u64()?;
        input.take(24)?;
        let segments = input.count(MAX_ITEMS, SEGMENT_BYTES)?;
        if segment_count != segments as u64 {
            return Err(Error::CorruptRecord);
        }
        charge(segments, std::mem::size_of::<SegmentSnapshot>() + 512)?;
        input.take(segments * SEGMENT_BYTES)?;
        let pages = input.count(MAX_ITEMS, PAGE_ENTRY_BYTES)?;
        charge(pages, std::mem::size_of::<(PageId, IndexedPage)>() + 512)?;
        for _ in 0..pages {
            charge(input.descriptor_bytes()?, 4)?;
            input.take(PAGE_FIELD_BYTES - 4)?;
            let pins = input.count(MAX_ITEMS, PIN_BYTES)?;
            charge(pins, std::mem::size_of::<(String, u64)>())?;
            for _ in 0..pins {
                charge(input.string()?.len(), 1)?;
                input.take(8)?;
            }
        }
        let metadata = input.count(MAX_ITEMS, DESCRIPTOR_BYTES)?;
        charge(metadata, std::mem::size_of::<VersionMetadata>() + 512)?;
        for _ in 0..metadata {
            charge(input.descriptor_bytes()?, 4)?;
        }
        let holds = input.count(MAX_ITEMS, HELD_RECORD_BYTES)?;
        if holds != 0 {
            return Err(Error::CorruptRecord);
        }
    }
    if !input.0.is_empty() {
        return Err(Error::CorruptRecord);
    }
    Ok(used)
}

/// Untrusted ordering hint only. Full length, digest and structure are checked
/// after reading the selected slot, never used to authorize installation.
pub(crate) fn sequence_hint(bytes: &[u8]) -> Result<u64> {
    if bytes.len() < HEADER_BYTES
        || &bytes[..8] != MAGIC
        || u32::from_le_bytes(bytes[8..12].try_into().unwrap()) != CHECKPOINT_VERSION
    {
        return Err(Error::CorruptRecord);
    }
    Ok(u64::from_le_bytes(bytes[16..24].try_into().unwrap()))
}

fn validate_descriptor(metadata: &VersionMetadata) -> Result<()> {
    let version = &metadata.version;
    if version.object.cache.0.is_empty()
        || version.object.cache.0.len() > MAX_STRING_BYTES
        || version.etag.as_bytes().len() > MAX_STRING_BYTES
        || metadata.length > crate::model::MAX_WIRE_INTEGER
    {
        return Err(Error::CorruptRecord);
    }
    StrongEtag::parse(version.etag.as_bytes()).map_err(|_| Error::CorruptRecord)?;
    Ok(())
}
fn version_key(version: &ObjectVersion) -> (&str, &[u8; 32], &[u8]) {
    (
        &version.object.cache.0,
        &version.object.key.0,
        version.etag.as_bytes(),
    )
}
/// The one page size shared by every entry of `shards`; the default when
/// there are no entries. Mixed sizes are a corrupt cut.
pub fn shards_page_size(shards: &[ShardImage]) -> Result<racer_wire::object::PageSize> {
    let mut sizes = shards
        .iter()
        .flat_map(|shard| shard.index.entries.iter().map(|(_, entry)| entry.page_size));
    let first = sizes.next().unwrap_or_default();
    if sizes.all(|size| size == first) {
        Ok(first)
    } else {
        Err(Error::CorruptRecord)
    }
}

fn validate_image(image: &CheckpointImage) -> Result<()> {
    if image.version != CHECKPOINT_VERSION
        || image.cluster.0.len() != CLUSTER_BYTES
        || !racer_crypto::identity::canonical_uuid(&image.cluster.0)
        || image.shards.is_empty()
        || image.shards.len() > MAX_SHARDS
        || image.shards.iter().any(|shard| {
            shard
                .index
                .entries
                .iter()
                .any(|(_, entry)| entry.page_size != image.page_size)
        })
    {
        return Err(Error::CorruptRecord);
    }
    let mut workers = IndexSet::<_, FixedHash>::default();
    let mut pages = IndexSet::<_, FixedHash>::default();
    let mut lengths: IndexMap<&ObjectVersion, &VersionMetadata, FixedHash> = IndexMap::default();
    for shard in &image.shards {
        if !workers.insert(shard.worker) {
            return Err(Error::CorruptRecord);
        }
        shard.validate()?;
        for (page, _) in &shard.index.entries {
            if !pages.insert(page) {
                return Err(Error::CorruptRecord);
            }
        }
        for metadata in shard
            .index
            .metadata
            .iter()
            .chain(shard.index.entries.iter().map(|(_, entry)| &entry.metadata))
        {
            if let Some(old) = lengths.get(&metadata.version)
                && !old.compatible(metadata)
            {
                return Err(Error::CorruptRecord);
            }
            lengths.insert(&metadata.version, metadata);
        }
    }
    Ok(())
}

struct Encoder(Vec<u8>);
impl Encoder {
    fn writer(&mut self) -> racer_wire::codec::Writer<'_> {
        racer_wire::codec::Writer::new(
            &mut self.0,
            MAX_CHECKPOINT_BYTES - DIGEST_BYTES,
            racer_wire::codec::Endian::Little,
        )
    }
    fn bytes(&mut self, bytes: &[u8]) -> Result<()> {
        self.writer().bytes(bytes).map_err(|_| Error::CorruptRecord)
    }
    fn u32(&mut self, value: u32) -> Result<()> {
        self.writer().u32(value).map_err(|_| Error::CorruptRecord)
    }
    fn u64(&mut self, value: u64) -> Result<()> {
        self.writer().u64(value).map_err(|_| Error::CorruptRecord)
    }
    fn count(&mut self, value: usize) -> Result<()> {
        self.writer().count(value).map_err(|_| Error::CorruptRecord)
    }
    fn string(&mut self, value: &[u8]) -> Result<()> {
        // Descriptor validation owns field limits; preserve the u32 wire bound.
        self.writer()
            .length_prefixed(value, u32::MAX as usize)
            .map_err(|_| Error::CorruptRecord)
    }
    fn descriptor(&mut self, metadata: &VersionMetadata) -> Result<()> {
        self.string(metadata.version.object.cache.0.as_bytes())?;
        self.bytes(&metadata.version.object.key.0)?;
        self.string(metadata.version.etag.as_bytes())?;
        self.u64(metadata.length)?;
        self.string(
            metadata
                .content_type
                .as_ref()
                .map_or(&[][..], |v| v.as_bytes()),
        )?;
        Ok(())
    }
}
impl<'a> Decoder<'a> {
    fn descriptor_bytes(&mut self) -> Result<usize> {
        let cache = self.string()?.len();
        self.take(32)?;
        let etag = self.string()?.len();
        self.take(8)?;
        let mime = self.string()?.len();
        Ok(cache + etag + mime)
    }
    fn count(&mut self, max: usize, minimum_bytes: usize) -> Result<usize> {
        self.read(|reader| reader.count(max, minimum_bytes))
    }
    fn string(&mut self) -> Result<&'a [u8]> {
        self.read(|reader| reader.length_prefixed(MAX_STRING_BYTES))
    }
    fn descriptor(&mut self) -> Result<VersionMetadata> {
        let cache = std::str::from_utf8(self.string()?)
            .map_err(|_| Error::CorruptRecord)?
            .to_owned();
        let key = CacheKey(self.array()?);
        let etag = StrongEtag::parse(self.string()?).map_err(|_| Error::CorruptRecord)?;
        let length = self.u64()?;
        let value = self.string()?;
        let content_type = if value.is_empty() {
            None
        } else {
            Some(crate::model::ContentType::parse(value).map_err(|_| Error::CorruptRecord)?)
        };
        Ok(VersionMetadata {
            content_type,
            version: ObjectVersion {
                object: ObjectId {
                    cache: CacheId(cache),
                    key,
                },
                etag,
            },
            length,
        })
    }
}

#[cfg(test)]
// Standalone store fixtures use the production candidate scanner and cache-scoped
// filter, but do not create an application worker directory. This test-only
// loader is not compiled into the dataplane.
impl Recovery {
    pub(crate) fn load(
        &self,
        env: &racer_io::Env,
        alignment: Alignment,
    ) -> Operation<'_, Option<CheckpointImage>> {
        self.load_filtered(env, alignment, |_, _| true)
    }
    pub(super) fn load_filtered(
        &self,
        env: &racer_io::Env,
        alignment: Alignment,
        available: impl Fn(&CacheId, KeyId) -> bool,
    ) -> Operation<'_, Option<CheckpointImage>> {
        let result = read_candidates(env, &self.directory).map(|cuts| {
            cuts.into_iter().find_map(|(_, mut image)| {
                Recovery::filter_available(&mut image, |_| true, &available);
                let valid = image.shards.iter().all(|s| {
                    s.geometry.matches_alignment(alignment)
                        && self.geometry.get().is_none_or(|g| s.geometry == g)
                }) && image
                    .shards
                    .iter()
                    .find(|s| s.worker == self.index.worker())
                    .is_some_and(|s| self.index.validate_snapshot(&s.index).is_ok());
                valid.then_some(image)
            })
        });
        Box::pin(async move { result })
    }
}

#[cfg(test)]
mod budget_tests {
    use super::*;

    fn metadata() -> VersionMetadata {
        VersionMetadata {
            version: ObjectVersion {
                object: ObjectId {
                    cache: CacheId(crate::test_support::security::CACHE.into()),
                    key: CacheKey([7; 32]),
                },
                etag: StrongEtag::parse(b"\"checkpoint\"").unwrap(),
            },
            length: crate::model::PAGE_BYTES,
            content_type: None,
        }
    }

    #[test]
    fn descriptor_charge_counts_each_string_and_prefix_once() {
        for mime in [None, Some(b"application/octet-stream".as_slice())] {
            let mut metadata = metadata();
            metadata.content_type = mime.map(|m| crate::model::ContentType::parse(m).unwrap());
            for strings in [false, true] {
                if strings {
                    metadata.version.object.cache.0 = "c".repeat(MAX_STRING_BYTES);
                    metadata.version.etag = StrongEtag::parse(
                        format!("\"{}\"", "e".repeat(MAX_STRING_BYTES - 2)).as_bytes(),
                    )
                    .unwrap();
                }
                let mut encoder = Encoder(Vec::new());
                encoder.descriptor(&metadata).unwrap();
                assert_eq!(snapshot_metadata_bytes(&metadata), encoder.0.len());
                assert_eq!(snapshot_entry_bytes(&metadata), encoder.0.len() + 56);
                assert_eq!(DESCRIPTOR_BYTES, 52);
                assert_eq!(PAGE_ENTRY_BYTES, 108);
            }
        }
    }

    /// A full single-shard cut over `segments` segments with `per_segment`
    /// short records each and one catalog entry.
    fn full_image(segments: u64, per_segment: usize) -> CheckpointImage {
        let alignment = Alignment::new(4096, 4096, 4096).unwrap();
        let segment_bytes = 4 * 4096u64;
        let geometry =
            CheckpointGeometry::new(segment_bytes * segments, segment_bytes, segments, alignment)
                .unwrap();
        let store = Segments::from_geometry(geometry.allocation_geometry().unwrap()).unwrap();
        let metadata = metadata();
        let mut entries = Vec::new();
        let mut leases = Vec::new();
        for number in 0..segments as usize * per_segment {
            let (lease, extent) = store.append(4096).unwrap();
            let mut descriptor = metadata.clone();
            descriptor.version.object.key.0[..8].copy_from_slice(&(number as u64).to_le_bytes());
            entries.push((
                PageId {
                    version: descriptor.version.clone(),
                    number: PageNumber(0),
                },
                IndexedPage {
                    pins: vec![],
                    page_size: racer_wire::object::PageSize::DEFAULT,
                    metadata: descriptor,
                    key_id: crate::model::key_id_from_generation(1, 1).unwrap(),
                    location: RecordLocation {
                        segment: lease.id(),
                        generation: lease.generation(),
                        extent,
                    },
                },
            ));
            leases.push(lease);
        }
        CheckpointImage {
            version: CHECKPOINT_VERSION,
            page_size: racer_wire::object::PageSize::DEFAULT,
            cluster: crate::store::checkpoint::test_cluster(),
            sequence: 1,
            shards: vec![ShardImage {
                worker: WorkerId(0),
                geometry,
                index: IndexSnapshot {
                    entries,
                    metadata: vec![metadata],
                },
                segments: store.snapshot(),
            }],
        }
    }

    #[test]
    fn checkpoint_restores_overlapping_prefill_pins_before_eviction() {
        use super::super::page_table::SegmentClock;
        use futures::executor::block_on;

        let env = racer_io::Env::host();
        let mut image = full_image(1, 1);
        let shard = image.shards.pop().unwrap();
        let geometry = shard.geometry;
        let page = shard.index.entries[0].0.clone();
        let worker = || {
            let index = Rc::new(PageTable::new(
                WorkerId(0),
                1,
                crate::test_support::availability(&env),
                env.ctx.clock.clone(),
            ));
            index.set_page_capacity(1).unwrap();
            let segments =
                Rc::new(Segments::from_geometry(geometry.allocation_geometry().unwrap()).unwrap());
            let recovery = Recovery::new(PathBuf::new(), index.clone(), segments.clone());
            recovery.configure_geometry(geometry).unwrap();
            (index, segments, recovery)
        };
        let (index, segments, recovery) = worker();
        block_on(recovery.install_shard(Some(shard))).unwrap();
        let checkpoint = Rc::new(Checkpointer::new(PathBuf::new(), index.clone(), segments));
        checkpoint.configure_geometry(geometry).unwrap();
        let generation = checkpoint.generation();
        assert!(!index.pin(&page, "b", 2, None).unwrap());
        let token = crate::store::ReadToken {
            page: page.clone(),
            location: index.lookup(&page).unwrap().unwrap().location,
        };
        assert!(index.pin(&page, "b", 2, Some(&token)).unwrap());
        assert_ne!(checkpoint.generation(), generation);
        assert!(index.pin(&page, "a", 1, None).unwrap());
        let generation = checkpoint.generation();
        assert!(index.pin(&page, "b", 1, None).unwrap());
        index.retain_pins(|_| Some(0));
        assert_eq!(checkpoint.generation(), generation);

        let budget = snapshot_base_bytes(1).unwrap()
            + snapshot_entry_bytes(&metadata())
            + snapshot_metadata_bytes(&metadata())
            + 2 * snapshot_pin_bytes("a");
        assert!(matches!(
            block_on(checkpoint.snapshot_incremental(budget - 1)),
            Err(Error::Overloaded)
        ));
        image
            .shards
            .push(block_on(checkpoint.snapshot_incremental(budget)).unwrap());
        let bytes = encode(&image).unwrap();
        assert_eq!(snapshot_image_bytes(&image.shards).unwrap(), bytes.len());
        let needed = recovery_memory(&bytes, usize::MAX).unwrap();
        assert!(matches!(
            decode_with_budget(&bytes, needed - 1),
            Err(Error::Overloaded)
        ));
        let mut restored = decode_with_budget(&bytes, needed).unwrap();
        let (index, segments, recovery) = worker();
        block_on(recovery.install_shard(restored.shards.pop())).unwrap();
        let clock = SegmentClock::new(index.clone(), segments, 1);
        assert_eq!(clock.reclaim_now(), Err(Error::Overloaded));
        let generation = index.generation();
        index.retain_pins(|_| Some(2));
        assert_ne!(index.generation(), generation);
        assert_eq!(clock.reclaim_now(), Err(Error::Overloaded));
        assert!(index.lookup(&page).unwrap().is_some());
        index.retain_pins(|uid| (uid == "a").then_some(0));
        clock.reclaim_now().unwrap();
        assert!(index.lookup(&page).unwrap().is_none());
    }

    /// Entries an image's segment table does not cover are dropped, so an
    /// image taken while writes and reuse continue still validates.
    #[test]
    fn retain_consistent_drops_uncovered_duplicate_and_overlapping_entries() {
        let mut image = full_image(2, 1);
        let shard = &mut image.shards[0];
        let kept = shard.index.entries.clone();
        let mut stale_generation = kept[0].clone();
        stale_generation.0.number = PageNumber(1);
        stale_generation.1.location.generation = Generation(9);
        let mut past_used = kept[1].clone();
        past_used.0.number = PageNumber(2);
        past_used.1.location.extent = Extent::new(3 * 4096, 4096).unwrap();
        let mut free_segment = kept[1].clone();
        free_segment.0.number = PageNumber(3);
        free_segment.1.location.segment = SegmentId(1);
        free_segment.1.location.extent = Extent::new(4 * 4096 + 3 * 4096, 4096).unwrap();
        let mut overlapping = kept[1].clone();
        overlapping.0.number = PageNumber(4);
        let duplicate = kept[0].clone();
        shard.index.entries.extend([
            stale_generation,
            past_used,
            free_segment,
            overlapping,
            duplicate,
        ]);
        assert!(shard.validate().is_err());
        shard.retain_consistent().unwrap();
        let pages = |entries: &[(PageId, IndexedPage)]| {
            entries
                .iter()
                .map(|(page, _)| page.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(pages(&shard.index.entries), pages(&kept));
        shard.validate().unwrap();
    }

    #[test]
    fn planned_budget_writes_and_recovers_a_full_cut() {
        let strings = descriptor_string_bytes(&metadata());
        for (segments, per_segment) in [(1, 0), (1, 4), (64, 4), (512, 2)] {
            let mut image = full_image(segments, per_segment);
            for (_, entry) in &mut image.shards[0].index.entries {
                entry
                    .pins
                    .push(("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".into(), 1));
            }
            let bytes = encode(&image).unwrap();
            let pages = segments as usize * per_segment;
            let budget = checkpoint_budget(1, segments as usize, pages, 1, strings);
            // Whatever the planned budget lets the writer publish, recovery accepts.
            assert_eq!(publishable(&bytes, budget), Ok(()));
            assert!(bytes.len() <= MAX_CHECKPOINT_BYTES);
            let decoded = decode_with_budget(&bytes, budget).unwrap();
            assert_eq!(decoded.shards[0].index.entries.len(), pages);
            // The writer refuses a cut that recovery would skip.
            let needed = recovery_memory(&bytes, usize::MAX).unwrap();
            assert_eq!(publishable(&bytes, needed - 1), Err(Error::Overloaded));
            assert!(decode_with_budget(&bytes, needed - 1).is_err());
        }
    }

    /// Validation and encoding run on a helper thread, not the polling
    /// reactor, and produce exactly what inline encoding produces.
    #[test]
    fn offloaded_encode_runs_off_the_reactor_and_matches_inline() {
        let image = full_image(64, 4);
        let budget = usize::MAX / 2;
        let inline = encode_checked(&image, budget).unwrap();
        let encoded = futures::executor::block_on(encode_offloaded(image, budget));
        assert_eq!(
            encoded.thread.as_deref(),
            Some(racer_io::xthread::job::NAME)
        );
        assert_eq!(encoded.result.unwrap(), inline);
        // Failures on the helper are reported, not lost.
        let mut bad = full_image(1, 1);
        bad.version += 1;
        let encoded = futures::executor::block_on(encode_offloaded(bad, budget));
        assert_eq!(encoded.result, Err(Error::CorruptRecord));
        // A cut over budget is refused before any slot write.
        let encoded = futures::executor::block_on(encode_offloaded(full_image(64, 4), 1));
        assert_eq!(encoded.result, Err(Error::Overloaded));
    }

    #[test]
    fn planned_budget_covers_per_shard_writer_split_and_saturates() {
        let strings = 256;
        let one = checkpoint_budget(1, 1000, 3000, 48, strings);
        let many = checkpoint_budget(86, 1000, 3000, 48, strings);
        // Writers snapshot each shard against budget / (4 * workers).
        let shard = SHARD_BYTES + 1000 * SEGMENT_BYTES + 3000 * (PAGE_ENTRY_BYTES + strings);
        assert!(many / (4 * 86) >= shard);
        assert!(many >= 86 * one / 2);
        assert_eq!(
            checkpoint_budget(usize::MAX, usize::MAX, 1, 1, 1),
            usize::MAX
        );
    }

    #[test]
    fn segment_charge_handles_empty_full_and_overflow() {
        assert_eq!(snapshot_base_bytes(0), Ok(SHARD_BYTES));
        assert_eq!(snapshot_base_bytes(1), Ok(SHARD_BYTES + 25));
        assert_eq!(snapshot_base_bytes(64), Ok(SHARD_BYTES + 25 * 64));
        assert_eq!(snapshot_base_bytes(usize::MAX), Err(Error::Overloaded));
    }

    #[test]
    fn image_charge_exactly_matches_encoding_at_record_capacity() {
        let alignment = Alignment::new(4096, 4096, 4096).unwrap();
        let full_record = alignment
            .extent(
                0,
                crate::model::PAGE_BYTES as usize + 16 + super::super::MAX_HEADER_BYTES,
            )
            .unwrap()
            .length();
        // Include a full 1 GiB segment, plus short records that pack more densely.
        for (segment_bytes, record_bytes) in [(1 << 30, full_record), (4 * 4096, 4096)] {
            let capacity = segment_bytes / record_bytes;
            for records in [0, 1, capacity] {
                let geometry = CheckpointGeometry::new(
                    segment_bytes as u64,
                    segment_bytes as u64,
                    1,
                    alignment,
                )
                .unwrap();
                let segments =
                    Segments::from_geometry(geometry.allocation_geometry().unwrap()).unwrap();
                let metadata = metadata();
                let mut entries = Vec::new();
                for number in 0..records {
                    let (lease, extent) = segments.append(record_bytes).unwrap();
                    let mut descriptor = metadata.clone();
                    descriptor.version.object.key.0[..8]
                        .copy_from_slice(&(number as u64).to_le_bytes());
                    entries.push((
                        PageId {
                            version: descriptor.version.clone(),
                            number: PageNumber(0),
                        },
                        IndexedPage {
                            pins: vec![],
                            page_size: racer_wire::object::PageSize::DEFAULT,
                            metadata: descriptor,
                            key_id: crate::model::key_id_from_generation(1, 1).unwrap(),
                            location: RecordLocation {
                                segment: lease.id(),
                                generation: lease.generation(),
                                extent,
                            },
                        },
                    ));
                }
                let segments = segments.snapshot();
                let image = CheckpointImage {
                    version: CHECKPOINT_VERSION,
                    page_size: racer_wire::object::PageSize::DEFAULT,
                    cluster: crate::store::checkpoint::test_cluster(),
                    sequence: 1,
                    shards: vec![ShardImage {
                        worker: WorkerId(0),
                        geometry,
                        index: IndexSnapshot {
                            entries,
                            metadata: vec![metadata],
                        },
                        segments,
                    }],
                };
                let encoded = encode(&image).unwrap();
                assert_eq!(snapshot_image_bytes(&image.shards).unwrap(), encoded.len());
                let decoded = decode(&encoded).unwrap();
                assert_eq!(encode(&decoded).unwrap(), encoded);
            }
        }
    }

    #[test]
    fn empty_shard_exact_budget_and_unconfigured_zero_segments() {
        let env = racer_io::Env::host();
        let index = Rc::new(PageTable::new(
            WorkerId(0),
            1,
            crate::test_support::availability(&env),
            racer_io::Clock::host(),
        ));
        let segments = Rc::new(Segments::new(4096));
        let checkpoint = Rc::new(Checkpointer::new(PathBuf::new(), index, segments.clone()));
        assert_eq!(segments.count(), 0);
        assert!(matches!(
            futures::executor::block_on(checkpoint.snapshot_incremental(0)),
            Err(Error::InvalidConfiguration)
        ));
        let alignment = Alignment::new(4096, 4096, 4096).unwrap();
        segments.configure(4096, 1, alignment).unwrap();
        checkpoint
            .configure_geometry(CheckpointGeometry::new(4096, 4096, 1, alignment).unwrap())
            .unwrap();
        let budget = snapshot_base_bytes(1).unwrap();
        assert!(matches!(
            futures::executor::block_on(checkpoint.snapshot_incremental(budget - 1)),
            Err(Error::Overloaded)
        ));
        let shard = futures::executor::block_on(checkpoint.snapshot_incremental(budget)).unwrap();
        assert!(shard.index.entries.is_empty());
        // Taking an image never stops appends.
        assert!(segments.append(4096).is_ok());
    }
}
