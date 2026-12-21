//! Per-worker checkpoints: each worker recovers its own newest compatible
//! image before admission and writes its own image while running and after
//! drain.
//!
//! Workers neither pause writes nor freeze segment reuse for an image, so an
//! image is not a consistent cut. It keeps only entries its own segment table
//! covers, and reads re-check every record's page, generation, and AEAD tag,
//! so an entry made stale after the image was taken is a miss.

use super::*;
use crate::store::checkpoint::CheckpointImage;

/// Spacing of periodic checkpoint images on one worker.
const CHECKPOINT_INTERVAL: Duration = Duration::from_secs(5);

/// A reserved sequence and slot carried through I/O before the slot is committed.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Publication {
    sequence: u64,

    slot: usize,
}

/// A publication, the fingerprint it wrote (`None` when the image matched
/// the previous one and no I/O was issued), and the image's generation.
pub(super) type PeriodicOutcome = (Publication, Option<[u8; 32]>, u64);

/// One worker's checkpoint slot sequence and periodic schedule.
#[derive(Default)]
pub(super) struct CheckpointSlots {
    /// Highest recovered or reserved sequence, including failed publications.
    pub(super) last_sequence: u64,

    /// Slot of the newest valid image; the next write uses the other slot.
    last_slot: usize,

    /// Fingerprint of the last image this process wrote, if any. An
    /// identical image is not rewritten.
    last_fingerprint: Option<[u8; 32]>,

    /// Index and segment generation of the last written or matching image.
    written_generation: Option<u64>,

    /// Generation of the image being taken or written.
    pending_generation: Option<u64>,

    /// When the next periodic image may start.
    next: Option<std::time::Instant>,
}

impl CheckpointSlots {
    /// Reserve a sequence once; failed attempts never reuse their sequence.
    fn reserve(&mut self) -> Result<Publication> {
        let sequence = self
            .last_sequence
            .checked_add(1)
            .ok_or(Error::Unavailable)?;
        if self.last_slot > 1 {
            return Err(Error::Unavailable);
        }
        let slot = if self.last_sequence == 0 {
            0
        } else {
            self.last_slot ^ 1
        };
        self.last_sequence = sequence;
        Ok(Publication { sequence, slot })
    }

    /// Settle a publication: record a written image's fingerprint and slot,
    /// or release an unwritten reservation so slot alternation is unchanged.
    fn settled(&mut self, (publication, written, generation): PeriodicOutcome) -> Result<()> {
        if publication.sequence != self.last_sequence || publication.slot > 1 {
            return Err(Error::Unavailable);
        }
        match written {
            Some(fingerprint) => {
                self.last_slot = publication.slot;
                self.last_fingerprint = Some(fingerprint);
            }
            // No byte of this sequence reached disk, so reusing it is safe.
            None => self.last_sequence -= 1,
        }
        self.written_generation = Some(generation);
        Ok(())
    }
}

impl WorkerApplication {
    /// Keep the entries and standalone descriptors whose cache and page key
    /// are still available, so an image never retains unreadable pages.
    fn filter_image(&self, shard: &mut ShardImage) {
        shard.index.entries.retain(|(page, entry)| {
            self.caches
                .iter()
                .any(|c| c.id == page.version.object.cache)
                && self
                    .keys
                    .lease(
                        Some(&page.version.object.cache),
                        entry.key_id,
                        KeyPurpose::Page,
                    )
                    .is_ok()
        });
        shard.index.metadata.retain(|m| {
            self.caches.iter().any(|c| c.id == m.version.object.cache)
                && self
                    .keys
                    .active(&m.version.object.cache, KeyPurpose::Page)
                    .is_ok()
        });
    }

    /// Budget for one worker's image.
    fn image_budget(&self) -> usize {
        self.checkpoint_budget / self.node.count.max(1)
    }

    /// Reserve a slot and start writing `shard`. A periodic write is
    /// skipped when it matches the last image this process wrote.
    fn publish_image(
        &mut self,
        mut shard: ShardImage,
        generation: u64,
        scope: RequestScope,
        periodic: bool,
    ) -> Result<Operation<'static, PeriodicOutcome>> {
        self.filter_image(&mut shard);
        let publication = self.checkpoint_slots.reserve()?;
        let sequence = publication.sequence;
        let task = self.store.checkpoint.publish_changed_async(
            self.keys.cluster().clone(),
            vec![shard],
            self.runtime.reactor.clone(),
            scope,
            sequence,
            publication.slot,
            self.image_budget(),
            self.checkpoint_slots.last_fingerprint.filter(|_| periodic),
        )?;
        let metrics = self.telemetry.metrics.clone();
        Ok(Box::pin(async move {
            let written = task.await?;
            if written.is_some() {
                metrics.set_gauge(Gauge::CheckpointSequence, sequence);
            }
            Ok((publication, written, generation))
        }))
    }

    /// Write this worker's final image after drain.
    pub(super) async fn checkpoint(&mut self, deadline: &RequestScope) -> Result<()> {
        // Drain stopped starting periodic images. An image still being taken
        // is dropped; a write in flight finishes first so slots stay ordered.
        self.tasks.checkpoint_snapshot = None;
        if let Some(task) = self.tasks.checkpoint.take()
            && let Ok(outcome) = task.await
        {
            self.checkpoint_slots.settled(outcome)?;
        }
        let generation = self.store.checkpoint.generation();
        let shard = self
            .store
            .checkpoint
            .snapshot_incremental(self.image_budget() / 4)
            .await?;
        let outcome = self
            .publish_image(shard, generation, deadline.clone(), false)?
            .await?;
        self.checkpoint_slots.settled(outcome)
    }

    /// Advance this worker's periodic image: settle a finished write, take
    /// an image every [`CHECKPOINT_INTERVAL`] while the index or segment
    /// table changed, and start writing a finished image.
    pub(super) fn poll_checkpoint(&mut self, cx: &mut Context<'_>) -> Result<()> {
        if !self.started {
            return Ok(());
        }
        if let Some(task) = self.tasks.checkpoint.as_mut()
            && let Poll::Ready(result) = task.as_mut().poll(cx)
        {
            self.tasks.checkpoint = None;
            match result {
                Ok(outcome) => self.checkpoint_slots.settled(outcome)?,
                Err(error) => eprintln!(
                    "racer: worker={} stage=checkpoint error={error:?}",
                    self.worker.0
                ),
            }
        }
        if let Some(snapshot) = self.tasks.checkpoint_snapshot.as_mut() {
            let Poll::Ready(result) = snapshot.as_mut().poll(cx) else {
                return Ok(());
            };
            self.tasks.checkpoint_snapshot = None;
            let generation = self.checkpoint_slots.pending_generation.take();
            match (result, generation) {
                (Ok(shard), Some(generation)) => {
                    let scope = scope(&self.ctx().clock, self.timeout)?;
                    match self.publish_image(shard, generation, scope, true) {
                        Ok(task) => self.tasks.checkpoint = Some(task),
                        Err(error) => eprintln!(
                            "racer: worker={} stage=checkpoint error={error:?}",
                            self.worker.0
                        ),
                    }
                }
                (Err(error), _) => eprintln!(
                    "racer: worker={} stage=checkpoint error={error:?}",
                    self.worker.0
                ),
                (Ok(_), None) => {}
            }
            return Ok(());
        }
        if self.stopping || self.tasks.checkpoint.is_some() {
            return Ok(());
        }
        let now = self.ctx().now();
        let next = *self
            .checkpoint_slots
            .next
            .get_or_insert(now + CHECKPOINT_INTERVAL);
        if now < next {
            return Ok(());
        }
        self.checkpoint_slots.next = Some(now + CHECKPOINT_INTERVAL);
        let generation = self.store.checkpoint.generation();
        if self.checkpoint_slots.written_generation == Some(generation) {
            return Ok(());
        }
        self.checkpoint_slots.pending_generation = Some(generation);
        self.tasks.checkpoint_snapshot = Some(
            self.store
                .checkpoint
                .snapshot_incremental(self.image_budget() / 4),
        );
        Ok(())
    }

    /// Install this worker's newest compatible image, or start cold, then
    /// wait until every worker has done the same before admission.
    pub(super) async fn recover_worker(
        &mut self,
        geometry: CheckpointGeometry,
        startup: &RequestScope,
    ) -> Result<()> {
        let (newest, selected) = self.scan_checkpoints(geometry, startup).await?;
        if let Some((slot, sequence)) = newest {
            self.checkpoint_slots.last_sequence = sequence;
            self.checkpoint_slots.last_slot = slot;
        }
        let shard = selected.and_then(|image| image.shards.into_iter().next());
        self.store.recovery.install_shard(shard).await?;
        let node = self.node.clone();
        node.recovered.fetch_add(1, Ordering::AcqRel);
        std::future::poll_fn(|cx| {
            startup.check()?;
            if super::stop_requested() {
                return Poll::Ready(Err(Error::Canceled));
            }
            if node.recovered.load(Ordering::Acquire) >= node.count {
                Poll::Ready(Ok(()))
            } else {
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        })
        .await
    }

    /// Scan this worker's checkpoint slots newest first on the worker
    /// reactor, keeping at most one decoded image while validating it.
    /// Returns the newest decoded slot and sequence, and the first
    /// compatible image.
    async fn scan_checkpoints(
        &self,
        geometry: CheckpointGeometry,
        startup: &RequestScope,
    ) -> Result<(Option<(usize, u64)>, Option<CheckpointImage>)> {
        let node = &self.node;
        let snapshot = self.snapshots.current()?;
        let capacity = (
            self.store.writer.index().page_capacity(),
            self.store.writer.index().metadata_capacity(),
        );
        let directory = checkpoint_directory(&self.slab_directory, self.worker);
        let budget = self.image_budget();
        let live = (self.worker, geometry);
        let (live, snapshot, directory) = (&live, &snapshot, &directory);
        self.runtime
            .reactor
            .run(
                startup,
                None,
                racer_io::scoped::SubmissionKind::OtherIo,
                move |io, ctx| {
                    let (io, ctx) = (io.clone(), ctx.clone());
                    async move {
                        let scan = async {
                            let mut found =
                                crate::store::checkpoint::candidates(&io, directory, budget, &ctx)
                                    .await?;
                            let mut newest = None;
                            while let Some((slot, image)) =
                                crate::store::checkpoint::next_candidate(&mut found, &io, &ctx)
                                    .await
                            {
                                newest.get_or_insert((slot, image.sequence));
                                let selected = select(
                                    std::iter::once(image),
                                    live,
                                    &node.workers,
                                    capacity,
                                    &self.keys,
                                    &snapshot.caches,
                                    snapshot.page_size,
                                );
                                if selected.is_some() {
                                    return Ok((newest, selected));
                                }
                            }
                            Ok((newest, None))
                        };
                        Ok::<_, racer_io::Error>(scan.await)
                    }
                },
            )
            .await?
    }
}

/// The directory holding `worker`'s checkpoint slots.
pub(crate) fn checkpoint_directory(
    slab_directory: &std::path::Path,
    worker: WorkerId,
) -> std::path::PathBuf {
    slab_directory.join(format!("worker-{}", worker.0))
}

/// Select the newest compatible image of one worker without retaining two
/// decoded images.
fn select(
    candidates: impl IntoIterator<Item = CheckpointImage>,
    (worker, geometry): &(WorkerId, CheckpointGeometry),
    workers: &crate::read::dispatch::NodeDirectory,
    (page_capacity, metadata_capacity): (usize, usize),
    keys: &Keyring,
    caches: &[racer_wire::control::CacheDefinition],
    page_size: racer_wire::object::PageSize,
) -> Option<CheckpointImage> {
    candidates.into_iter().find_map(|mut image| {
        let sequence = image.sequence;
        // An image cut under another published page size cuts every page at
        // the wrong offsets: start cold rather than serve it.
        if image.page_size != page_size {
            eprintln!("racer: skipping checkpoint sequence {sequence} cut at another page size");
            return None;
        }
        // Key and cache IDs can repeat across clusters, so a foreign image
        // is only a stale hint.
        let compatible = &image.cluster == keys.cluster()
            && image.shards.len() == 1
            && image.shards[0].worker == *worker
            && image.shards[0].geometry == *geometry
            && page_capacity != 0;
        if !compatible {
            eprintln!("racer: skipping incompatible checkpoint sequence {sequence}");
            return None;
        }
        let available =
            |cache: &racer_wire::control::CacheId| caches.iter().any(|c| &c.id == cache);
        Recovery::filter_available(
            &mut image,
            |cache| available(cache) && keys.active(cache, KeyPurpose::Page).is_ok(),
            |cache, id| available(cache) && keys.lease(Some(cache), id, KeyPurpose::Page).is_ok(),
        );
        let shard = &image.shards[0];
        let valid =
            shard.validate().is_ok()
                && shard
                    .index
                    .validate_capacity(page_capacity, metadata_capacity)
                    .is_ok()
                && shard
                    .index
                    .entries
                    .iter()
                    .all(|(page, _)| workers.page_owner(page) == Ok(*worker))
                && shard.index.metadata.iter().all(|metadata| {
                    workers.metadata_owner(&metadata.version.object) == Ok(*worker)
                });
        if !valid {
            eprintln!("racer: skipping incompatible checkpoint sequence {sequence}");
            return None;
        }
        Some(image)
    })
}

#[cfg(test)]
mod tests {
    //! Slot sequencing and per-worker recovery compatibility.

    use super::*;
    use crate::store::checkpoint::CHECKPOINT_VERSION;
    use crate::store::page_table::IndexSnapshot;
    use page_alloc::Alignment;
    use page_alloc::Segments;

    #[test]
    fn slots_alternate_and_skipped_writes_release_their_sequence() {
        let mut slots = CheckpointSlots::default();
        let first = slots.reserve().unwrap();
        assert_eq!(
            first,
            Publication {
                sequence: 1,
                slot: 0
            }
        );
        slots.settled((first, Some([1; 32]), 7)).unwrap();
        assert_eq!(slots.written_generation, Some(7));
        let second = slots.reserve().unwrap();
        assert_eq!(
            second,
            Publication {
                sequence: 2,
                slot: 1
            }
        );
        // An identical image writes nothing and frees its sequence.
        slots.settled((second, None, 8)).unwrap();
        assert_eq!(slots.last_sequence, 1);
        assert_eq!(slots.written_generation, Some(8));
        let third = slots.reserve().unwrap();
        assert_eq!(
            third,
            Publication {
                sequence: 2,
                slot: 1
            }
        );
        // A failed write keeps its reserved sequence; the next one moves on.
        let fourth = slots.reserve().unwrap();
        assert_eq!(
            fourth,
            Publication {
                sequence: 3,
                slot: 1
            }
        );
        // A stale settlement is rejected and changes nothing.
        assert_eq!(
            slots.settled((third, Some([2; 32]), 9)),
            Err(Error::Unavailable)
        );
        assert_eq!(slots.last_slot, 0);
        slots.settled((fourth, Some([3; 32]), 9)).unwrap();
        assert_eq!(slots.last_slot, 1);
        assert_eq!(slots.reserve().unwrap().slot, 0);
        let mut full = CheckpointSlots {
            last_sequence: u64::MAX,
            ..Default::default()
        };
        assert_eq!(full.reserve(), Err(Error::Unavailable));
        assert_eq!(full.last_sequence, u64::MAX);
    }

    fn geometry() -> CheckpointGeometry {
        CheckpointGeometry::new(8192, 4096, 2, Alignment::new(4096, 4096, 4096).unwrap()).unwrap()
    }
    fn caches() -> Vec<racer_wire::control::CacheDefinition> {
        let mut cache = crate::app::tests::definition();
        cache.id = racer_wire::control::CacheId(crate::test_support::security::CACHE.into());
        vec![cache]
    }
    fn image(sequence: u64, ids: &[WorkerId]) -> CheckpointImage {
        CheckpointImage {
            version: CHECKPOINT_VERSION,
            page_size: racer_wire::object::PageSize::DEFAULT,
            cluster: crate::store::checkpoint::test_cluster(),
            sequence,
            shards: ids
                .iter()
                .map(|worker| {
                    let g = geometry();
                    let segments = Segments::new(g.segment_bytes);
                    segments
                        .configure(
                            g.slab_bytes,
                            g.segment_count as usize,
                            g.alignment().unwrap(),
                        )
                        .unwrap();
                    ShardImage {
                        worker: *worker,
                        geometry: g,
                        index: IndexSnapshot {
                            entries: vec![],
                            metadata: vec![],
                        },
                        segments: segments.snapshot(),
                    }
                })
                .collect(),
        }
    }
    #[test]
    fn changed_geometry_or_worker_skips_a_stale_image() {
        let env = racer_io::Env::host();
        let node = NodeState::on(env.ctx.clone());
        let keys = crate::test_support::security::keys(&env);
        let choose = |images: Vec<CheckpointImage>, live: (WorkerId, CheckpointGeometry)| {
            select(
                images,
                &live,
                &node.workers,
                (4, 4),
                &keys,
                &caches(),
                racer_wire::object::PageSize::DEFAULT,
            )
        };
        let zero = [WorkerId(0)];
        assert!(choose(vec![image(1, &zero)], (WorkerId(0), geometry())).is_some());
        // Larger slab, different segment size, another worker's image, and
        // an image holding several workers all start cold.
        let bigger =
            CheckpointGeometry::new(16384, 4096, 4, Alignment::new(4096, 4096, 4096).unwrap())
                .unwrap();
        assert!(choose(vec![image(1, &zero)], (WorkerId(0), bigger)).is_none());
        let segment =
            CheckpointGeometry::new(8192, 8192, 1, Alignment::new(4096, 4096, 4096).unwrap())
                .unwrap();
        assert!(choose(vec![image(1, &zero)], (WorkerId(0), segment)).is_none());
        assert!(choose(vec![image(1, &zero)], (WorkerId(1), geometry())).is_none());
        assert!(
            choose(
                vec![image(1, &[WorkerId(0), WorkerId(1)])],
                (WorkerId(0), geometry())
            )
            .is_none()
        );
        // Another page size starts cold too.
        let mut resized = image(4, &zero);
        resized.page_size = racer_wire::object::PageSize::new(64 << 10).unwrap();
        assert!(choose(vec![resized], (WorkerId(0), geometry())).is_none());
        // A newer compatible image wins over an older one; an older
        // compatible one is used when the newest is stale.
        assert_eq!(
            choose(
                vec![image(3, &zero), image(2, &zero)],
                (WorkerId(0), geometry())
            )
            .unwrap()
            .sequence,
            3
        );
        assert_eq!(
            choose(
                vec![image(3, &[WorkerId(1)]), image(2, &zero)],
                (WorkerId(0), geometry())
            )
            .unwrap()
            .sequence,
            2
        );
    }

    #[test]
    fn descriptors_owned_by_another_worker_skip_the_image() {
        use crate::model::CacheKey;
        use crate::model::ObjectId;
        use crate::model::ObjectVersion;
        use crate::model::StrongEtag;
        use crate::model::VersionMetadata;
        let env = racer_io::Env::host();
        let node = NodeState::new(
            vec![WorkerId(0), WorkerId(1)],
            16,
            racer_io::WorkerCtx::host(),
        )
        .unwrap();
        let keys = crate::test_support::security::keys(&env);
        let object = ObjectId {
            cache: racer_wire::control::CacheId(crate::test_support::security::CACHE.into()),
            key: CacheKey([3; 32]),
        };
        let owner = node.workers.metadata_owner(&object).unwrap();
        let other = if owner == WorkerId(0) {
            WorkerId(1)
        } else {
            WorkerId(0)
        };
        let mut wrong = image(2, &[other]);
        wrong.shards[0].index.metadata.push(VersionMetadata {
            content_type: None,
            version: ObjectVersion {
                object,
                etag: StrongEtag::test_value("one"),
            },
            length: 0,
        });
        assert_eq!(
            select(
                vec![wrong, image(1, &[other])],
                &(other, geometry()),
                &node.workers,
                (4, 4),
                &keys,
                &caches(),
                racer_wire::object::PageSize::DEFAULT
            )
            .unwrap()
            .sequence,
            1
        );
    }

    #[test]
    fn old_checkpoints_filter_removed_uids_unavailable_keys_and_standalone_metadata_before_install()
    {
        use crate::model::VersionMetadata;
        use crate::model::*;
        use crate::store::checkpoint;
        use crate::store::page_table::IndexedPage;
        use crate::store::page_table::RecordLocation;
        let env = racer_io::Env::host();
        let node = NodeState::new(vec![WorkerId(0)], 16, racer_io::WorkerCtx::host()).unwrap();
        let keys = crate::test_support::security::keys(&env);
        let caches = caches();
        let cache = caches[0].id.clone();
        let g = geometry();
        let geometry = (WorkerId(0), g);
        let mut old = image(8, &[WorkerId(0)]);
        let segments = Segments::new(g.segment_bytes);
        segments
            .configure(
                g.slab_bytes,
                g.segment_count as usize,
                g.alignment().unwrap(),
            )
            .unwrap();
        let append = segments.append(4096).unwrap();
        let metadata = VersionMetadata {
            content_type: None,
            version: ObjectVersion {
                object: ObjectId {
                    cache: cache.clone(),
                    key: CacheKey([0; 32]),
                },
                etag: StrongEtag::test_value("old"),
            },
            length: 3,
        };
        let page = PageId {
            version: metadata.version.clone(),
            number: PageNumber(0),
        };
        old.shards[0].index.entries.push((
            page.clone(),
            IndexedPage {
                pins: vec![],
                page_size: racer_wire::object::PageSize::DEFAULT,
                location: RecordLocation {
                    segment: append.0.id(),
                    generation: append.0.generation(),
                    extent: append.1,
                },
                metadata: metadata.clone(),
                key_id: crate::model::key_id_from_generation(1, 1).unwrap(),
            },
        ));
        drop(append);
        old.shards[0].segments = segments.snapshot();
        let mut standalone = metadata.clone();
        standalone.version.etag = StrongEtag::test_value("head-only");
        standalone.length = 0;
        old.shards[0].index.metadata.push(standalone.clone());
        // Both historical slots survive. Decode their exact bytes, as restart does.
        let bytes = checkpoint::encode(&old).unwrap();
        let decoded = || checkpoint::decode(&bytes).unwrap();
        let removed = select(
            vec![decoded(), decoded()],
            &geometry,
            &node.workers,
            (16, 16),
            &keys,
            &[],
            racer_wire::object::PageSize::DEFAULT,
        )
        .unwrap();
        assert!(removed.shards[0].index.entries.is_empty());
        assert!(removed.shards[0].index.metadata.is_empty());
        let retained = select(
            vec![decoded()],
            &geometry,
            &node.workers,
            (16, 16),
            &keys,
            &caches,
            racer_wire::object::PageSize::DEFAULT,
        )
        .unwrap();
        assert_eq!(retained.shards[0].index.entries.len(), 1);
        assert_eq!(retained.shards[0].index.metadata, vec![standalone]);
        let mut missing_page = decoded();
        missing_page.shards[0].index.entries[0].1.key_id = racer_wire::control::KeyId([99; 16]);
        let filtered = select(
            vec![missing_page],
            &geometry,
            &node.workers,
            (16, 16),
            &keys,
            &caches,
            racer_wire::object::PageSize::DEFAULT,
        )
        .unwrap();
        assert!(filtered.shards[0].index.entries.is_empty());
        assert_eq!(filtered.shards[0].index.metadata.len(), 1);
        keys.install(racer_wire::control::KeyringBundle {
            schema_version: racer_wire::control::KEYRING_SCHEMA_VERSION,
            cluster: keys.cluster().clone(),
            generation: racer_wire::control::BundleGeneration(2),
            peer_trust_roots: (*keys.peer_trust_roots().unwrap()).clone(),
            cache_keys: vec![],
        })
        .unwrap();
        let keyless = select(
            vec![decoded()],
            &geometry,
            &node.workers,
            (16, 16),
            &keys,
            &caches,
            racer_wire::object::PageSize::DEFAULT,
        )
        .unwrap();
        assert!(keyless.shards[0].index.entries.is_empty());
        assert!(keyless.shards[0].index.metadata.is_empty());
        let index = Rc::new(PageTable::new(
            WorkerId(0),
            16,
            crate::test_support::availability(&env),
            racer_io::Clock::host(),
        ));
        let segments = Rc::new(Segments::new(g.segment_bytes));
        segments
            .configure(
                g.slab_bytes,
                g.segment_count as usize,
                g.alignment().unwrap(),
            )
            .unwrap();
        let recovery = Recovery::new(std::path::PathBuf::new(), index.clone(), segments);
        recovery.configure_geometry(g).unwrap();
        futures::executor::block_on(recovery.install_shard(keyless.shards.into_iter().next()))
            .unwrap();
        assert!(index.lookup(&page).unwrap().is_none());
        assert!(index.version(&metadata.version).unwrap().is_none());
    }

    /// A cut from another cluster is skipped even when its cache UID and key ID
    /// both match a key leased by the local keyring. Key IDs carry a random
    /// suffix, so such a match is unlikely but possible. Only the cluster binds
    /// a cut to the keys that wrote it.
    #[test]
    fn foreign_cluster_cut_with_matching_cache_and_key_id_is_skipped() {
        use crate::model::VersionMetadata;
        use crate::model::*;
        use crate::store::checkpoint;
        use crate::store::page_table::IndexedPage;
        use crate::store::page_table::RecordLocation;
        let env = racer_io::Env::host();
        let node = NodeState::new(vec![WorkerId(0)], 16, racer_io::WorkerCtx::host()).unwrap();
        let keys = crate::test_support::security::keys(&env);
        let caches = caches();
        let g = geometry();
        let geometry = (WorkerId(0), g);
        let mut cut = image(5, &[WorkerId(0)]);
        let segments = Segments::new(g.segment_bytes);
        segments
            .configure(
                g.slab_bytes,
                g.segment_count as usize,
                g.alignment().unwrap(),
            )
            .unwrap();
        let append = segments.append(4096).unwrap();
        let metadata = VersionMetadata {
            content_type: None,
            version: ObjectVersion {
                object: ObjectId {
                    cache: caches[0].id.clone(),
                    key: CacheKey([0; 32]),
                },
                etag: StrongEtag::test_value("page"),
            },
            length: 3,
        };
        let key_id = crate::model::key_id_from_generation(1, 1).unwrap();
        assert!(
            keys.lease(Some(&caches[0].id), key_id, KeyPurpose::Page)
                .is_ok()
        );
        cut.shards[0].index.entries.push((
            PageId {
                version: metadata.version.clone(),
                number: PageNumber(0),
            },
            IndexedPage {
                pins: vec![],
                page_size: racer_wire::object::PageSize::DEFAULT,
                location: RecordLocation {
                    segment: append.0.id(),
                    generation: append.0.generation(),
                    extent: append.1,
                },
                metadata,
                key_id,
            },
        ));
        drop(append);
        cut.shards[0].segments = segments.snapshot();
        let same = checkpoint::encode(&cut).unwrap();
        let mut foreign_cut = checkpoint::decode(&same).unwrap();
        foreign_cut.cluster =
            racer_wire::control::ClusterId("44444444-4444-4444-8444-444444444444".into());
        foreign_cut.sequence = 6;
        let foreign = checkpoint::encode(&foreign_cut).unwrap();
        let decode = |bytes: &[u8]| checkpoint::decode(bytes).unwrap();
        let select_one = |candidates: Vec<CheckpointImage>| {
            select(
                candidates,
                &geometry,
                &node.workers,
                (16, 16),
                &keys,
                &caches,
                racer_wire::object::PageSize::DEFAULT,
            )
        };

        // Same-cluster restart keeps the page.
        let restarted = select_one(vec![decode(&same)]).unwrap();
        assert_eq!(restarted.cluster, *keys.cluster());
        assert_eq!(restarted.shards[0].index.entries.len(), 1);

        // A foreign cut alone gives a cold cache, not a startup error.
        assert!(select_one(vec![decode(&foreign)]).is_none());

        // A newer foreign cut falls back to the older same-cluster cut.
        let selected = select_one(vec![decode(&foreign), decode(&same)]).unwrap();
        assert_eq!(selected.sequence, 5);
        assert_eq!(selected.shards[0].index.entries.len(), 1);
    }
    #[test]
    fn distinct_live_catalog_and_page_capacities_select_an_installable_cut() {
        let env = racer_io::Env::host();
        let node = NodeState::new(vec![WorkerId(0)], 16, racer_io::WorkerCtx::host()).unwrap();
        let keys = crate::test_support::security::keys(&env);
        let geometry = (WorkerId(0), geometry());
        let candidate = |sequence, count| {
            let mut cut = image(sequence, &[WorkerId(0)]);
            for n in 0..count {
                cut.shards[0]
                    .index
                    .metadata
                    .push(crate::model::VersionMetadata {
                        content_type: None,
                        version: crate::model::ObjectVersion {
                            object: crate::model::ObjectId {
                                cache: caches()[0].id.clone(),
                                key: crate::model::CacheKey([0; 32]),
                            },
                            etag: crate::model::StrongEtag::test_value(&n.to_string()),
                        },
                        length: 0,
                    });
            }
            cut
        };
        // Real mismatch: page capacity admits two descriptors but the live
        // catalog admits only one. Selection must pick a cut that installs.
        let chosen = select(
            vec![candidate(2, 2), candidate(1, 1)],
            &geometry,
            &node.workers,
            (16, 1),
            &keys,
            &caches(),
            racer_wire::object::PageSize::DEFAULT,
        )
        .unwrap();
        assert_eq!(chosen.sequence, 1);
        let live = PageTable::new(
            WorkerId(0),
            1,
            crate::test_support::availability(&env),
            racer_io::Clock::host(),
        );
        live.set_page_capacity(16).unwrap();
        live.restore(chosen.shards.into_iter().next().unwrap().index)
            .unwrap();
        // The inverse mismatch must not discard a catalog that is larger than
        // the page index. Zero catalog capacity can still accept an empty cut.
        assert_eq!(
            select(
                vec![candidate(2, 2)],
                &geometry,
                &node.workers,
                (1, 2),
                &keys,
                &caches(),
                racer_wire::object::PageSize::DEFAULT
            )
            .unwrap()
            .sequence,
            2
        );
        assert!(
            select(
                vec![candidate(2, 1)],
                &geometry,
                &node.workers,
                (16, 0),
                &keys,
                &caches(),
                racer_wire::object::PageSize::DEFAULT
            )
            .is_none()
        );
        assert!(
            select(
                vec![candidate(1, 0)],
                &geometry,
                &node.workers,
                (16, 0),
                &keys,
                &caches(),
                racer_wire::object::PageSize::DEFAULT
            )
            .is_some()
        );
    }
}
