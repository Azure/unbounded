use super::*;
use crate::admission::AdmissionPolicy;
use crate::admission::ResourceClass;
use crate::error::Error;
use crate::error::Result;
use crate::memory::BufferPool;
use crate::memory::CiphertextCopy;
use crate::model::CacheKey;
use crate::model::ExpiresAt;
use crate::model::Nonce;
use crate::model::ObjectId;
use crate::model::ObjectMetadata;
use crate::model::ObjectVersion;
use crate::model::PageEnvelope;
use crate::model::PageId;
use crate::model::PageNumber;
use crate::model::RequestId;
use crate::model::StrongEtag;
use crate::model::WorkerId;
use crate::runtime::Reactor;
use crate::runtime::RequestScope;
use page_alloc::Alignment;
use page_alloc::Generation;
use page_alloc::SegmentId;
use page_alloc::SegmentState;
use page_alloc::Segments;
use page_alloc::Slab;
use racer_wire::control::CacheId;
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;
use std::time::Instant;

/// End of the real (unpadded) current header, including its digest.
fn real_header_end(bytes: &[u8]) -> usize {
    16 + super::header_fields_len(&mut super::Decoder(&bytes[16..])).unwrap()
        + super::HEADER_DIGEST_BYTES
}

mod index_pressure {
    use super::*;
    fn fixture(env: &racer_io::Env, capacity: usize) -> Fixture {
        let f = Fixture::new(env);
        let _ = futures::executor::block_on(f.store.open()).unwrap();
        f.reactor
            .init()
            .expect("index pressure tests require io_uring");
        f.store.writer.index().set_page_capacity(capacity).unwrap();
        f
    }
    fn persist(env: &racer_io::Env, f: &Fixture, number: u8) -> PageId {
        let copy = f.copy(number, 113);
        let id = copy.ciphertext.envelope().page.clone();
        f.enqueue(copy).unwrap();
        assert_eq!(
            drive(&f.reactor, f.store.writer.progress(1, &scope(env))).unwrap(),
            1
        );
        assert!(f.store.writer.index().lookup(&id).unwrap().is_some());
        id
    }
    #[test]
    fn small_records_turn_over_sealed_open_segment_and_checkpoint_recovers_only_live_mappings() {
        let env = racer_io::Env::host();
        let f = fixture(&env, 2);
        let index = f.store.writer.index();
        let first = persist(&env, &f, 1);
        let second = persist(&env, &f, 2);
        let before = segment_images(&f);
        assert_eq!(before[0].2, SegmentState::Open);
        assert_eq!(f.segments.free_count(), 1);
        let third = persist(&env, &f, 3);
        let fourth = persist(&env, &f, 4);
        assert!(index.lookup(&first).unwrap().is_none());
        assert!(index.lookup(&second).unwrap().is_none());
        assert_eq!(index.snapshot().unwrap().entries.len(), 2);
        // A full index seals the open tail and reclaims it as a whole
        // segment, advancing its generation.
        let after = segment_images(&f);
        assert!(after[0].1.0 > before[0].1.0, "{before:?} -> {after:?}");
        assert_eq!(f.store.writer.discarded_count(), 0);
        let image = futures::executor::block_on(f.store.checkpoint.snapshot_shard()).unwrap();
        futures::executor::block_on(f.store.checkpoint.publish(
            &env,
            crate::store::checkpoint::test_cluster(),
            vec![image],
        ))
        .unwrap();
        f.store.checkpoint.finish_snapshot();
        let loaded = futures::executor::block_on(
            f.store
                .recovery
                .load(&env, f.store.writer.slabs().alignment().unwrap()),
        )
        .unwrap()
        .unwrap();
        futures::executor::block_on(
            f.store
                .recovery
                .install_shard(loaded.shards.into_iter().next()),
        )
        .unwrap();
        assert!(index.lookup(&first).unwrap().is_none());
        assert!(index.lookup(&second).unwrap().is_none());
        for (id, number) in [(&third, 3), (&fourth, 4)] {
            let read = drive(&f.reactor, f.store.reader.read(id, &scope(&env)))
                .unwrap()
                .unwrap();
            assert_eq!(read.ciphertext.bytes(), vec![number; 129]);
        }
        persist(&env, &f, 5);
        assert!(index.snapshot().unwrap().entries.len() <= 2);
    }
    #[test]
    fn full_index_while_checkpoint_freezes_reuse_defers_write_until_publication() {
        let env = racer_io::Env::host();
        let f = fixture(&env, 2);
        let index = f.store.writer.index();
        persist(&env, &f, 1);
        persist(&env, &f, 2);
        // The snapshot freezes eviction and recycling but thaws appends.
        let image =
            futures::executor::block_on(f.store.checkpoint.snapshot_incremental(1 << 30)).unwrap();
        assert!(f.segments.reuse_frozen());
        let copy = f.copy(3, 113);
        let third = copy.ciphertext.envelope().page.clone();
        f.enqueue(copy).unwrap();
        // The index is full and no entry can be reclaimed while frozen: the
        // page stays queued instead of being discarded as write_failed.
        assert_eq!(
            drive(&f.reactor, f.store.writer.progress(4, &scope(&env))).unwrap(),
            1
        );
        assert!(index.lookup(&third).unwrap().is_none());
        assert_eq!(f.store.writer.discarded_count(), 0);
        assert_eq!(f.store.writer.pending_count(), 1);
        assert_eq!(f.store.writer.queued_count(), 1);
        assert!(f.store.writer.space_deferred());
        assert!(!f.store.writer.can_start_progress());
        assert_eq!(
            f.metrics.count(crate::telemetry::Event::DirtyWriteDeferred),
            1
        );
        // A deferred writer does not retry while still frozen.
        assert_eq!(
            drive(&f.reactor, f.store.writer.progress(4, &scope(&env))).unwrap(),
            0
        );
        assert_eq!(
            f.metrics.count(crate::telemetry::Event::DirtyWriteDeferred),
            1
        );
        futures::executor::block_on(f.store.checkpoint.publish(
            &env,
            crate::store::checkpoint::test_cluster(),
            vec![image],
        ))
        .unwrap();
        f.store.checkpoint.finish_snapshot();
        assert!(!f.store.writer.space_deferred());
        assert!(f.store.writer.can_start_progress());
        assert_eq!(
            drive(&f.reactor, f.store.writer.progress(4, &scope(&env))).unwrap(),
            1
        );
        assert!(index.lookup(&third).unwrap().is_some());
        // The starved freeze was observed and the headroom gauges published.
        let eviction = &f.store.eviction;
        assert!(eviction.target() >= eviction.reserve());
        assert_eq!(
            f.metrics.gauge(crate::telemetry::Gauge::FreeSegmentTarget),
            eviction.target() as u64
        );
        assert_eq!(
            f.metrics.gauge(crate::telemetry::Gauge::FreeSegments),
            eviction.free_count() as u64
        );
        assert_eq!(f.store.writer.discarded_count(), 0);
        assert_eq!(f.store.writer.pending_count(), 0);
        for event in [
            crate::telemetry::Event::DirtyDiscardWriteFailed,
            crate::telemetry::Event::DirtyDiscardWriteFailedIndexFull,
            crate::telemetry::Event::DirtyDiscardWriteFailedNoSpace,
        ] {
            assert_eq!(f.metrics.count(event), 0, "{event:?}");
        }
        let read = drive(&f.reactor, f.store.reader.read(&third, &scope(&env)))
            .unwrap()
            .unwrap();
        assert_eq!(read.ciphertext.bytes(), vec![3; 129]);
    }
    #[test]
    fn replacement_does_not_evict_neighbors_or_let_old_tokens_remove_new_mapping() {
        let env = racer_io::Env::host();
        let f = fixture(&env, 2);
        let first = persist(&env, &f, 1);
        let second = persist(&env, &f, 2);
        let (_, token) = drive(
            &f.reactor,
            f.store.reader.read_with_token(&first, &scope(&env)),
        )
        .unwrap()
        .unwrap();
        let index = f.store.writer.index();
        let neighbor = index.lookup(&second).unwrap().unwrap().location;
        let old = index.lookup(&first).unwrap().unwrap().location;
        // A healthy resident is deduplicated. Only invalidation warrants a rewrite.
        f.store.reader.invalidate(&token).unwrap();
        persist(&env, &f, 1);
        let replacement = index.lookup(&first).unwrap().unwrap().location;
        assert_ne!(old, replacement);
        f.store.reader.invalidate(&token).unwrap();
        assert_eq!(index.lookup(&first).unwrap().unwrap().location, replacement);
        assert_eq!(index.lookup(&second).unwrap().unwrap().location, neighbor);
        assert_eq!(index.snapshot().unwrap().entries.len(), 2);
    }
    #[test]
    fn index_eviction_during_read_cannot_resurrect_copy_or_recycle_active_generation() {
        let env = racer_io::Env::host();
        let f = fixture(&env, 1);
        let first = persist(&env, &f, 1);
        let index = f.store.writer.index();
        let old = index.lookup(&first).unwrap().unwrap().location;
        let (_, token) = drive(
            &f.reactor,
            f.store.reader.read_with_token(&first, &scope(&env)),
        )
        .unwrap()
        .unwrap();
        let held = f.store.writer.lease(&old).unwrap();
        let request = scope(&env);
        let mut read = f.store.reader.read(&first, &request);
        assert!(
            read.as_mut()
                .poll(&mut Context::from_waker(futures::task::noop_waker_ref()))
                .is_pending()
        );
        persist(&env, &f, 2);
        assert!(drive(&f.reactor, read).unwrap().is_none());
        // The full index sealed and evicted the open segment; leases keep it
        // from recycling.
        let segments = &f.segments;
        assert_eq!(segments.state(old.segment).unwrap(), SegmentState::Evicting);
        assert_eq!(
            segments.recycle(old.segment).map_err(Error::from),
            Err(Error::Overloaded)
        );
        drop(held);
        segments.recycle(old.segment).unwrap();
        assert!(segments.lease(old.segment, old.generation).is_err());
        persist(&env, &f, 1);
        let new = index.lookup(&first).unwrap().unwrap().location;
        assert_ne!(new.generation, old.generation);
        f.store.reader.invalidate(&token).unwrap();
        assert_eq!(index.lookup(&first).unwrap().unwrap().location, new);
    }
    #[test]
    fn cache_removal_during_pressure_write_prevents_late_publication() {
        let env = racer_io::Env::host();
        let f = fixture(&env, 1);
        let first = persist(&env, &f, 1);
        let copy = f.copy(2, 113);
        let second = copy.ciphertext.envelope().page.clone();
        f.enqueue(copy).unwrap();
        let request = scope(&env);
        let mut write = f.store.writer.progress(1, &request);
        assert!(
            write
                .as_mut()
                .poll(&mut Context::from_waker(futures::task::noop_waker_ref()))
                .is_pending()
        );
        assert!(f.store.writer.index().lookup(&first).unwrap().is_none());
        f.store
            .writer
            .remove_cache(&CacheId(crate::test_support::security::CACHE.into()))
            .unwrap();
        drive(&f.reactor, write).unwrap();
        assert!(f.store.writer.index().lookup(&second).unwrap().is_none());
        assert!(f.store.writer.is_idle());
        assert_eq!(f.admission.used(ResourceClass::DirtyCiphertext), 0);
        f.store.writer.reclaim_idle_buffer();
        assert_eq!(f.admission.used(ResourceClass::Ciphertext), 0);
        assert!(f.enqueue(f.copy(3, 113)).is_ok());
    }
    #[test]
    fn partial_eviction_completes_in_flight_reads_without_resurrecting_or_reusing() {
        let env = racer_io::Env::host();
        let f = fixture(&env, 8);
        let ids = [
            persist(&env, &f, 1),
            persist(&env, &f, 2),
            persist(&env, &f, 3),
        ];
        let index = f.store.writer.index();
        let location = index.lookup(&ids[0]).unwrap().unwrap().location;
        let held = f.store.writer.lease(&location).unwrap();
        let used = f.segments.snapshot()[0].used_bytes;
        drop(
            f.segments
                .append(f.segments.segment_bytes() as usize - used as usize)
                .unwrap(),
        );
        drop(
            f.segments
                .append(f.segments.segment_bytes() as usize)
                .unwrap(),
        );
        let request = scope(&env);
        let mut reads: Vec<_> = ids
            .iter()
            .map(|id| f.store.reader.read(id, &request))
            .collect();
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        for read in &mut reads {
            assert!(read.as_mut().poll(&mut cx).is_pending());
        }
        let clock = catalog::SegmentClock::with_budget(
            index.clone(),
            f.segments.clone(),
            2,
            catalog::ReclaimBudget {
                segment_visits: 4,
                mapping_removals: 1,
            },
        );
        assert_eq!(clock.reclaim_now(), Err(Error::Overloaded));
        assert_eq!(index.snapshot().unwrap().entries.len(), 2);
        assert_eq!(
            f.segments.state(location.segment).unwrap(),
            SegmentState::Evicting
        );
        assert_eq!(
            f.segments.free_count(),
            1,
            "empty candidates still make progress"
        );
        for (id, read) in ids.iter().zip(reads) {
            let retained = index.lookup(id).unwrap().is_some();
            let copy = drive(&f.reactor, read).unwrap();
            assert_eq!(
                copy.is_some(),
                retained,
                "removed mappings must not resurrect"
            );
            if let Some(copy) = copy {
                let number = ids.iter().position(|candidate| candidate == id).unwrap() as u8 + 1;
                assert_eq!(copy.ciphertext.bytes(), vec![number; 129]);
            }
        }
        assert_eq!(clock.reclaim_now(), Err(Error::Overloaded));
        assert_eq!(index.snapshot().unwrap().entries.len(), 1);
        assert_eq!(clock.reclaim_now(), Err(Error::Overloaded));
        assert!(index.snapshot().unwrap().entries.is_empty());
        assert_eq!(f.segments.snapshot()[0].generation, location.generation);
        assert_eq!(f.segments.free_count(), 1, "held lease still fences reuse");
        drop(held);
        clock.reclaim_now().unwrap();
        assert_eq!(f.segments.free_count(), 2);
        assert_ne!(f.segments.snapshot()[0].generation, location.generation);
    }
}

#[test]
fn hard_hold_persist_confirms_publication_and_protects_pending() {
    let simulation = racer_io::sim::SimOs::new();
    let env = racer_io::Env::sim(&simulation, racer_io::WorkerCtx::host());
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().unwrap();
    let copy = f.copy(1, 113);
    let id = copy.ciphertext.envelope().page.clone();
    let until = racer_io::Clock::host().wall_now() + Duration::from_secs(60);
    let index = f.store.writer.index();
    index.reserve_hold(&id.version, 1, until).unwrap();
    f.enqueue(copy.clone()).unwrap();
    assert_eq!(f.store.writer.discard_unsubmitted(), 0);
    assert_eq!(f.store.writer.reclaim_ciphertext(None, usize::MAX), 0);
    assert_eq!(f.store.writer.pending_count(), 1);
    assert!(index.lookup(&id).unwrap().is_none());
    drive(
        &f.reactor,
        f.store.writer.persist_held(copy.clone(), &scope(&env)),
    )
    .unwrap();
    assert!(index.lookup(&id).unwrap().is_some());
    assert_eq!(f.store.writer.pending_count(), 0);
    let first = index.lookup(&id).unwrap().unwrap().location;
    drive(&f.reactor, f.store.writer.persist_held(copy, &scope(&env))).unwrap();
    assert_eq!(index.lookup(&id).unwrap().unwrap().location, first);
    index.release_hold(&id.version).unwrap();
    assert_eq!(index.hold_expiry(&id.version), Some(until));
}

#[test]
fn hard_hold_write_failure_is_not_success_and_unused_capacity_releases() {
    use racer_io::sim::{Fault, SimOs};
    let simulation = SimOs::new();
    let env = racer_io::Env::sim(&simulation, racer_io::WorkerCtx::host());
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().unwrap();
    let copy = f.copy(1, 113);
    let id = copy.ciphertext.envelope().page.clone();
    let index = f.store.writer.index();
    assert_eq!(
        drive(
            &f.reactor,
            f.store.writer.persist_held(copy.clone(), &scope(&env))
        ),
        Err(Error::Unavailable)
    );
    index
        .reserve_hold(
            &id.version,
            1,
            racer_io::Clock::host().wall_now() + Duration::from_secs(60),
        )
        .unwrap();
    simulation.inject("write", Fault::Errno(libc::EIO)).unwrap();
    assert_eq!(
        drive(&f.reactor, f.store.writer.persist_held(copy, &scope(&env))),
        Err(Error::Io)
    );
    assert!(index.lookup(&id).unwrap().is_none());
    index.release_hold(&id.version).unwrap();
    assert_eq!(index.hold_expiry(&id.version), None);
}

#[test]
fn hard_hold_checkpoint_roundtrip_restores_only_live_disk_reservations() {
    use crate::store::checkpoint;
    let simulation = racer_io::sim::SimOs::new();
    let env = racer_io::Env::sim(&simulation, racer_io::WorkerCtx::host());
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().unwrap();
    let copy = f.copy(1, 113);
    let id = copy.ciphertext.envelope().page.clone();
    let index = f.store.writer.index();
    let until = racer_io::Clock::host().wall_now() + Duration::from_secs(60);
    index.reserve_hold(&id.version, 1, until).unwrap();
    let before = index.hold_epoch(&id.version).unwrap();
    drive(&f.reactor, f.store.writer.persist_held(copy, &scope(&env))).unwrap();
    let shard = futures::executor::block_on(f.store.checkpoint.snapshot_shard()).unwrap();
    f.store.checkpoint.finish_snapshot();
    let bytes = checkpoint::encode(&checkpoint::CheckpointImage {
        version: checkpoint::CHECKPOINT_VERSION,
        page_size: racer_wire::object::PageSize::DEFAULT,
        cluster: crate::store::checkpoint::test_cluster(),
        sequence: 1,
        shards: vec![shard],
    })
    .unwrap();
    let image = checkpoint::decode(&bytes).unwrap();
    futures::executor::block_on(
        f.store
            .recovery
            .install_shard(image.shards.into_iter().next()),
    )
    .unwrap();
    // Only the remaining duration survives; the wall deadline is recomputed.
    let restored_until = index.hold_expiry(&id.version).unwrap();
    assert!(restored_until <= until + Duration::from_secs(1));
    assert!(restored_until + Duration::from_secs(5) > until);
    // Holder identities are not persisted: a restored page has one holder.
    assert_eq!(index.hold_holders(&id), 1);
    // A restored hold is a new lifetime: releases issued before the restore
    // cannot reach it, while its own epoch still releases the page.
    let restored = index.hold_epoch(&id.version).unwrap();
    assert_ne!(restored, before);
    let page = std::iter::once(id.number).collect();
    index.release_hold_pages(&id.version, &page, before);
    assert_eq!(index.hold_holders(&id), 1);
    index.release_hold_pages(&id.version, &page, restored);
    assert_eq!(index.hold_holders(&id), 0);
    assert_eq!(index.hold_expiry(&id.version), None);
    let mut image = checkpoint::decode(&bytes).unwrap();
    assert_eq!(image.shards[0].holds.len(), 1);
    // A cut taken after the hold ended carries no hold record.
    image.shards[0].holds.clear();
    futures::executor::block_on(
        f.store
            .recovery
            .install_shard(image.shards.into_iter().next()),
    )
    .unwrap();
    assert_eq!(index.hold_expiry(&id.version), None);
    assert!(index.lookup(&id).unwrap().is_some());
}
#[test]
fn checkpoint_generation_tracks_content_mutations_and_holds() {
    let simulation = racer_io::sim::SimOs::new();
    let env = racer_io::Env::sim(&simulation, racer_io::WorkerCtx::host());
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().unwrap();
    let checkpoint = &f.store.checkpoint;
    let index = f.store.writer.index();
    let start = checkpoint.generation().unwrap();
    // Reads and checkpoint snapshots leave the generation unchanged.
    let shard = futures::executor::block_on(checkpoint.snapshot_incremental(1 << 30)).unwrap();
    checkpoint.finish_snapshot();
    assert_eq!(checkpoint.generation(), Some(start));
    let copy = f.copy(1, 113);
    let id = copy.ciphertext.envelope().page.clone();
    index.touch(&id);
    index.expire_holds(16);
    assert_eq!(checkpoint.generation(), Some(start));
    // A hold disables skipping until it ends; the hold itself is a mutation.
    let until = racer_io::Clock::host().wall_now() + Duration::from_secs(60);
    index.reserve_hold(&id.version, 1, until).unwrap();
    assert_eq!(checkpoint.generation(), None);
    drive(&f.reactor, f.store.writer.persist_held(copy, &scope(&env))).unwrap();
    assert_eq!(checkpoint.generation(), None);
    let epoch = index.hold_epoch(&id.version).unwrap();
    index.release_hold_pages(&id.version, &std::iter::once(id.number).collect(), epoch);
    let after = checkpoint.generation().unwrap();
    assert_ne!(after, start);
    // A stored page changes the next cut, and the generation moved with it.
    let next = futures::executor::block_on(checkpoint.snapshot_incremental(1 << 30)).unwrap();
    checkpoint.finish_snapshot();
    assert_ne!(next.index.entries.len(), shard.index.entries.len());
    assert_eq!(checkpoint.generation(), Some(after));
    // Removing it is a mutation too.
    let location = index.lookup(&id).unwrap().unwrap().location;
    index.remove_if_matches(&id, &location);
    assert_ne!(checkpoint.generation(), Some(after));
}

static NEXT: AtomicU64 = AtomicU64::new(0);

#[test]
fn hard_hold_checkpoint_frozen_arrival_sleeps_until_thaw_without_discard() {
    struct Wakes(std::sync::atomic::AtomicUsize);
    impl futures::task::ArcWake for Wakes {
        fn wake_by_ref(this: &std::sync::Arc<Self>) {
            this.0.fetch_add(1, Ordering::Relaxed);
        }
    }
    let simulation = racer_io::sim::SimOs::new();
    let env = racer_io::Env::sim(&simulation, racer_io::WorkerCtx::host());
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().unwrap();
    let cut = futures::executor::block_on(f.store.checkpoint.snapshot_shard()).unwrap();
    assert!(cut.index.entries.is_empty());
    let copy = f.copy(1, 113);
    let id = copy.ciphertext.envelope().page.clone();
    let until = racer_io::Clock::host().wall_now() + Duration::from_secs(60);
    f.store
        .writer
        .index()
        .reserve_hold(&id.version, 1, until)
        .unwrap();
    let request = scope(&env);
    let mut held = f.store.writer.persist_held(copy, &request);
    let wakes = std::sync::Arc::new(Wakes(std::sync::atomic::AtomicUsize::new(0)));
    let waker = futures::task::waker(wakes.clone());
    let mut cx = Context::from_waker(&waker);
    for _ in 0..4 {
        assert!(held.as_mut().poll(&mut cx).is_pending());
    }
    assert_eq!(wakes.0.load(Ordering::Relaxed), 0);
    assert_eq!(f.store.writer.pending_count(), 1);
    assert_eq!(f.store.writer.writes_in_flight(), 0);
    assert_eq!(f.store.writer.discarded_count(), 0);
    // Direct progress callers must also obey the pause, not just warming.
    let background_scope = scope(&env);
    let mut background = f.store.writer.progress(1, &background_scope);
    assert!(background.as_mut().poll(&mut cx).is_pending());
    drop(background);
    f.store.checkpoint.finish_snapshot();
    assert_eq!(wakes.0.load(Ordering::Relaxed), 1);
    drive(&f.reactor, held).unwrap();
    assert_eq!(f.store.writer.index().held_page_expiry(&id), Some(until));
    assert_eq!(f.store.writer.discarded_count(), 0);
}

#[test]
fn hard_hold_checkpoint_fences_warm_owned_publication_and_restores_veto() {
    use racer_io::sim::{Fault, SimOs};
    let simulation = SimOs::new();
    let env = racer_io::Env::sim(&simulation, racer_io::WorkerCtx::host());
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().unwrap();
    let copy = f.copy(1, 113);
    let id = copy.ciphertext.envelope().page.clone();
    let index = f.store.writer.index();
    let until = racer_io::Clock::host().wall_now() + Duration::from_secs(60);
    index.reserve_hold(&id.version, 1, until).unwrap();
    simulation.inject("write", Fault::Delay(6)).unwrap();
    let request = scope(&env);
    let mut held = f.store.writer.persist_held(copy, &request);
    let mut cx = Context::from_waker(futures::task::noop_waker_ref());
    assert!(held.as_mut().poll(&mut cx).is_pending());
    assert_eq!(f.store.writer.writes_in_flight(), 1);
    let mut snapshot = f.store.checkpoint.snapshot_incremental(1024 * 1024);
    assert!(snapshot.as_mut().poll(&mut cx).is_pending());
    assert!(f.store.writer.paused.get());
    drive(&f.reactor, held).unwrap();
    let shard = drive(&f.reactor, snapshot).unwrap();
    assert_eq!(shard.index.entries.len(), 1);
    assert_eq!(shard.holds.len(), 1);
    f.store.checkpoint.finish_snapshot();
    let encoded = crate::store::checkpoint::encode(&crate::store::checkpoint::CheckpointImage {
        version: crate::store::checkpoint::CHECKPOINT_VERSION,
        page_size: racer_wire::object::PageSize::DEFAULT,
        cluster: crate::store::checkpoint::test_cluster(),
        sequence: 1,
        shards: vec![shard],
    })
    .unwrap();
    let restored = crate::store::checkpoint::decode(&encoded).unwrap();
    futures::executor::block_on(
        f.store
            .recovery
            .install_shard(restored.shards.into_iter().next()),
    )
    .unwrap();
    let expiry = index.held_page_expiry(&id).unwrap();
    assert!(expiry <= until + Duration::from_secs(1) && expiry + Duration::from_secs(5) > until);
    let segment = index.lookup(&id).unwrap().unwrap().location.segment;
    assert!(!index.can_reclaim(segment));
    drop(f.segments.append(32 * 1024 * 1024).unwrap());
    f.store.eviction.reclaim_now().unwrap();
    assert!(index.lookup(&id).unwrap().is_some());
}

#[test]
fn hard_hold_checkpoint_abandoned_pause_reopens_writer() {
    let simulation = racer_io::sim::SimOs::new();
    let env = racer_io::Env::sim(&simulation, racer_io::WorkerCtx::host());
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.store.writer.busy.set(true);
    let busy = Busy(&f.store.writer);
    let mut snapshot = f.store.checkpoint.snapshot_incremental(1024 * 1024);
    assert!(
        snapshot
            .as_mut()
            .poll(&mut Context::from_waker(futures::task::noop_waker_ref()))
            .is_pending()
    );
    assert!(f.store.writer.paused.get());
    drop(snapshot);
    assert!(!f.store.writer.paused.get());
    assert!(f.store.writer.waiters.borrow().is_empty());
    drop(busy);
}

#[test]
fn hard_hold_checkpoint_captures_hold_added_during_index_traversal() {
    let simulation = racer_io::sim::SimOs::new();
    let env = racer_io::Env::sim(&simulation, racer_io::WorkerCtx::host());
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    let index = f.store.writer.index();
    index.set_page_capacity(256).unwrap();
    let mut first = None;
    for number in 0..129 {
        let copy = f.copy(number, 113);
        let id = copy.ciphertext.envelope().page.clone();
        let (lease, extent) = f.segments.append(4096).unwrap();
        index
            .publish(
                id.clone(),
                catalog::IndexedPage {
                    page_size: racer_wire::object::PageSize::DEFAULT,
                    location: catalog::RecordLocation {
                        segment: lease.id(),
                        generation: lease.generation(),
                        extent,
                    },
                    metadata: copy.metadata.immutable(),
                    key_id: copy.ciphertext.envelope().key_id,
                },
            )
            .unwrap();
        first.get_or_insert(id);
    }
    let id = first.unwrap();
    let mut snapshot = f.store.checkpoint.snapshot_incremental(1024 * 1024);
    assert!(
        snapshot
            .as_mut()
            .poll(&mut Context::from_waker(futures::task::noop_waker_ref()))
            .is_pending()
    );
    let until = racer_io::Clock::host().wall_now() + Duration::from_secs(60);
    index.reserve_hold(&id.version, 1, until).unwrap();
    let shard = futures::executor::block_on(snapshot).unwrap();
    assert_eq!(shard.holds.len(), 1);
    f.store.checkpoint.finish_snapshot();
    futures::executor::block_on(f.store.recovery.install_shard(Some(shard))).unwrap();
    let expiry = index.held_page_expiry(&id).unwrap();
    assert!(expiry <= until + Duration::from_secs(1) && expiry + Duration::from_secs(5) > until);
}

#[test]
fn hard_hold_cancel_waits_for_stalled_background_writer_without_self_wakes() {
    use racer_io::sim::{Fault, SimOs};
    struct Wakes(std::sync::atomic::AtomicUsize);
    impl futures::task::ArcWake for Wakes {
        fn wake_by_ref(this: &std::sync::Arc<Self>) {
            this.0.fetch_add(1, Ordering::Relaxed);
        }
    }
    let simulation = SimOs::new();
    let env = racer_io::Env::sim(&simulation, racer_io::WorkerCtx::host());
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().unwrap();
    let copy = f.copy(1, 113);
    let id = copy.ciphertext.envelope().page.clone();
    let index = f.store.writer.index();
    let until = racer_io::Clock::host().wall_now() + Duration::from_secs(60);
    index.reserve_hold(&id.version, 1, until).unwrap();
    f.enqueue(copy.clone()).unwrap();
    assert_eq!(index.release_hold(&id.version), Err(Error::Overloaded));
    simulation.inject("write", Fault::Delay(6)).unwrap();
    let background_scope = scope(&env);
    let mut background = f.store.writer.progress(1, &background_scope);
    assert!(
        background
            .as_mut()
            .poll(&mut Context::from_waker(futures::task::noop_waker_ref()))
            .is_pending()
    );
    assert_eq!(f.store.writer.writes_in_flight(), 1);
    let request = scope(&env);
    let mut held = f.store.writer.persist_held(copy.clone(), &request);
    let wakes = std::sync::Arc::new(Wakes(std::sync::atomic::AtomicUsize::new(0)));
    let waker = futures::task::waker(wakes.clone());
    let mut cx = Context::from_waker(&waker);
    assert!(held.as_mut().poll(&mut cx).is_pending());
    request.cancel().unwrap();
    for _ in 0..4 {
        assert!(held.as_mut().poll(&mut cx).is_pending());
    }
    assert_eq!(wakes.0.load(Ordering::Relaxed), 0);
    assert_eq!(index.release_hold(&id.version), Err(Error::Overloaded));
    assert_eq!(f.store.writer.waiters.borrow().len(), 1);

    // Dropped followers unregister, and excess followers are bounded.
    let follower_scope = scope(&env);
    let mut follower = f.store.writer.persist_held(copy.clone(), &follower_scope);
    assert!(follower.as_mut().poll(&mut cx).is_pending());
    let excess_scope = scope(&env);
    let mut excess = f.store.writer.persist_held(copy, &excess_scope);
    assert_eq!(
        excess.as_mut().poll(&mut cx),
        Poll::Ready(Err(Error::Overloaded))
    );
    drop(excess);
    drop(follower);
    assert_eq!(f.store.writer.waiters.borrow().len(), 1);

    drive(&f.reactor, background).unwrap();
    assert_eq!(wakes.0.load(Ordering::Relaxed), 1);
    assert_eq!(f.store.writer.writes_in_flight(), 0);
    assert_eq!(
        held.as_mut().poll(&mut cx),
        Poll::Ready(Err(Error::Canceled))
    );
    assert!(f.store.writer.waiters.borrow().is_empty());
    index.release_hold(&id.version).unwrap();
    assert_eq!(index.held_page_expiry(&id), Some(until));
}

#[test]
fn hard_hold_cancel_removes_unsubmitted_ticket_after_background_fence() {
    let simulation = racer_io::sim::SimOs::new();
    let env = racer_io::Env::sim(&simulation, racer_io::WorkerCtx::host());
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().unwrap();
    let copy = f.copy(1, 113);
    let id = copy.ciphertext.envelope().page.clone();
    let index = f.store.writer.index();
    index
        .reserve_hold(
            &id.version,
            1,
            racer_io::Clock::host().wall_now() + Duration::from_secs(60),
        )
        .unwrap();
    f.store.writer.busy.set(true);
    let busy = Busy(&f.store.writer);
    let request = scope(&env);
    let mut held = f.store.writer.persist_held(copy, &request);
    let mut cx = Context::from_waker(futures::task::noop_waker_ref());
    assert!(held.as_mut().poll(&mut cx).is_pending());
    request.cancel().unwrap();
    assert!(held.as_mut().poll(&mut cx).is_pending());
    assert_eq!(f.store.writer.discard_unsubmitted(), 0);
    drop(busy);
    assert_eq!(
        held.as_mut().poll(&mut cx),
        Poll::Ready(Err(Error::Canceled))
    );
    assert_eq!(f.store.writer.pending_count(), 0);
    index.release_hold(&id.version).unwrap();
    assert_eq!(index.hold_expiry(&id.version), None);
}

#[test]
fn hard_hold_cancel_fences_kernel_write_after_background_future_is_dropped() {
    use racer_io::sim::{Fault, SimOs};
    let simulation = SimOs::new();
    let env = racer_io::Env::sim(&simulation, racer_io::WorkerCtx::host());
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().unwrap();
    let copy = f.copy(1, 113);
    let id = copy.ciphertext.envelope().page.clone();
    let index = f.store.writer.index();
    index
        .reserve_hold(
            &id.version,
            1,
            racer_io::Clock::host().wall_now() + Duration::from_secs(60),
        )
        .unwrap();
    f.enqueue(copy.clone()).unwrap();
    simulation.inject("write", Fault::Delay(6)).unwrap();
    let background_scope = scope(&env);
    let mut background = f.store.writer.progress(1, &background_scope);
    let mut cx = Context::from_waker(futures::task::noop_waker_ref());
    assert!(background.as_mut().poll(&mut cx).is_pending());
    let request = scope(&env);
    let mut held = f.store.writer.persist_held(copy, &request);
    assert!(held.as_mut().poll(&mut cx).is_pending());
    request.cancel().unwrap();
    drop(background);
    assert_eq!(f.store.writer.pending_count(), 0);
    assert_eq!(f.store.writer.writes_in_flight(), 1);
    assert!(held.as_mut().poll(&mut cx).is_pending());
    assert_eq!(index.release_hold(&id.version), Err(Error::Overloaded));
    assert_eq!(drive(&f.reactor, held), Err(Error::Canceled));
    assert_eq!(f.store.writer.writes_in_flight(), 0);
    index.release_hold(&id.version).unwrap();
    assert_eq!(index.hold_expiry(&id.version), None);
    assert!(f.store.writer.waiters.borrow().is_empty());
}
fn assert_prefetch_released(f: &Fixture) {
    assert_eq!(f.store.writer.pending_count(), 0);
    assert_eq!(f.store.writer.queued_count(), 0);
    assert_eq!(f.store.writer.writes_in_flight(), 0);
    assert!(f.store.writer.waiters.borrow().is_empty());
    assert_eq!(f.admission.used(ResourceClass::DirtyCiphertext), 0);
    f.store.writer.reclaim_idle_buffer();
    assert_eq!(f.admission.used(ResourceClass::Ciphertext), 0);
}

#[test]
fn prefetch_cancel_before_submission_removes_queued_ticket() {
    let simulation = racer_io::sim::SimOs::new();
    let env = racer_io::Env::sim(&simulation, racer_io::WorkerCtx::host());
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().unwrap();
    let copy = f.copy(1, 113);
    let id = copy.ciphertext.envelope().page.clone();
    // A busy background writer keeps the copy queued and unsubmitted.
    f.store.writer.busy.set(true);
    let busy = Busy(&f.store.writer);
    let request = scope(&env);
    let mut prefetch = f.store.writer.persist_prefetched(copy, &request);
    let mut cx = Context::from_waker(futures::task::noop_waker_ref());
    assert!(prefetch.as_mut().poll(&mut cx).is_pending());
    assert_eq!(f.store.writer.pending_count(), 1);
    assert_eq!(f.store.writer.waiters.borrow().len(), 1);
    request.cancel().unwrap();
    assert!(prefetch.as_mut().poll(&mut cx).is_pending());
    drop(busy);
    assert_eq!(
        prefetch.as_mut().poll(&mut cx),
        Poll::Ready(Err(Error::Canceled))
    );
    drop(prefetch);
    assert!(f.store.writer.index().lookup(&id).unwrap().is_none());
    assert_prefetch_released(&f);
}

#[test]
fn prefetch_cancel_waits_for_accepted_write() {
    use racer_io::sim::{Fault, SimOs};
    let simulation = SimOs::new();
    let env = racer_io::Env::sim(&simulation, racer_io::WorkerCtx::host());
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().unwrap();
    let copy = f.copy(1, 113);
    let id = copy.ciphertext.envelope().page.clone();
    simulation.inject("write", Fault::Delay(6)).unwrap();
    let request = scope(&env);
    let mut prefetch = f.store.writer.persist_prefetched(copy, &request);
    let mut cx = Context::from_waker(futures::task::noop_waker_ref());
    assert!(prefetch.as_mut().poll(&mut cx).is_pending());
    assert_eq!(f.store.writer.writes_in_flight(), 1);
    request.cancel().unwrap();
    for _ in 0..4 {
        assert!(prefetch.as_mut().poll(&mut cx).is_pending());
        assert_eq!(f.store.writer.writes_in_flight(), 1);
    }
    assert_eq!(drive(&f.reactor, prefetch), Err(Error::Canceled));
    assert_eq!(f.store.writer.writes_in_flight(), 0);
    let _ = f.store.writer.index().lookup(&id).unwrap();
    assert_prefetch_released(&f);
}

#[test]
fn prefetch_write_failure_is_not_admitted() {
    use racer_io::sim::{Fault, SimOs};
    let simulation = SimOs::new();
    let env = racer_io::Env::sim(&simulation, racer_io::WorkerCtx::host());
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().unwrap();
    let copy = f.copy(1, 113);
    let id = copy.ciphertext.envelope().page.clone();
    simulation.inject("write", Fault::Errno(libc::EIO)).unwrap();
    // Progress absorbs cache I/O failures, so the caller sees no admission.
    assert_eq!(
        drive(
            &f.reactor,
            f.store.writer.persist_prefetched(copy, &scope(&env))
        ),
        Err(Error::Unavailable)
    );
    assert!(f.store.writer.index().lookup(&id).unwrap().is_none());
    assert_prefetch_released(&f);
    // The failure is not sticky: a retry persists the copy.
    drive(
        &f.reactor,
        f.store
            .writer
            .persist_prefetched(f.copy(1, 113), &scope(&env)),
    )
    .unwrap();
    assert!(f.store.writer.index().lookup(&id).unwrap().is_some());
}

#[test]
fn prefetch_unheld_queued_copy_discarded_is_not_admitted() {
    let simulation = racer_io::sim::SimOs::new();
    let env = racer_io::Env::sim(&simulation, racer_io::WorkerCtx::host());
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().unwrap();
    let copy = f.copy(1, 113);
    let id = copy.ciphertext.envelope().page.clone();
    f.store.writer.busy.set(true);
    let busy = Busy(&f.store.writer);
    let request = scope(&env);
    let mut prefetch = f.store.writer.persist_prefetched(copy, &request);
    let mut cx = Context::from_waker(futures::task::noop_waker_ref());
    assert!(prefetch.as_mut().poll(&mut cx).is_pending());
    // Without a hold, the queued copy is discardable under pressure.
    assert_eq!(f.store.writer.discard_unsubmitted(), 1);
    drop(busy);
    assert_eq!(
        prefetch.as_mut().poll(&mut cx),
        Poll::Ready(Err(Error::Unavailable))
    );
    drop(prefetch);
    assert!(f.store.writer.index().lookup(&id).unwrap().is_none());
    assert_prefetch_released(&f);
}

#[test]
fn disk_observability_publication_read_and_pending_cleanup() {
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().unwrap();
    let retention = f.store.writer.retention();
    let copy = f.copy(1, 113);
    let id = copy.ciphertext.envelope().page.clone();
    f.enqueue(copy).unwrap();
    f.enqueue(f.copy(1, 113)).unwrap();
    assert_eq!(retention.snapshot().pending_payload_bytes, 113);
    assert_eq!(retention.snapshot().disk[0].published_pages, 0);
    // Ownership is sampled at publication, not captured at queue insertion.
    retention.set_ownership(Rc::new(|_| true));
    drive(&f.reactor, f.store.writer.progress(1, &scope(&env))).unwrap();
    assert_eq!(retention.snapshot().pending_payload_bytes, 0);
    assert_eq!(retention.snapshot().indexed_payload_bytes, 113);
    assert_eq!(retention.snapshot().disk[1].published_pages, 1);
    assert_eq!(retention.snapshot().disk[1].published_payload_bytes, 113);
    assert_eq!(f.enqueue(f.copy(1, 113)), Ok(0));
    assert_eq!(retention.snapshot().disk[1].published_pages, 1);
    let (_, token) = drive(
        &f.reactor,
        f.store.reader.read_with_token(&id, &scope(&env)),
    )
    .unwrap()
    .unwrap();
    retention.set_ownership(Rc::new(|_| false));
    assert!(
        drive(&f.reactor, f.store.reader.read(&id, &scope(&env)))
            .unwrap()
            .is_some()
    );
    assert_eq!(retention.snapshot().disk[1].read_payload_bytes, 113);
    assert_eq!(retention.snapshot().disk[0].read_payload_bytes, 113);
    let canceled = scope(&env);
    canceled.cancel().unwrap();
    assert!(drive(&f.reactor, f.store.reader.read(&id, &canceled)).is_err());
    f.store.reader.invalidate(&token).unwrap();
    assert!(
        drive(&f.reactor, f.store.reader.read(&id, &scope(&env)))
            .unwrap()
            .is_none()
    );
    assert_eq!(retention.snapshot().disk[0].read_payload_bytes, 113);
    assert_eq!(retention.snapshot().indexed_payload_bytes, 0);
    f.enqueue(f.copy(2, 3)).unwrap();
    f.enqueue(f.copy(3, 7)).unwrap();
    assert_eq!(retention.snapshot().pending_payload_bytes, 10);
    assert_eq!(f.store.writer.discard_unsubmitted(), 2);
    assert_eq!(retention.snapshot().pending_payload_bytes, 0);
    f.enqueue(f.copy(4, 9)).unwrap();
    f.store.writer.cancel_pending_writes().unwrap();
    assert_eq!(retention.snapshot().pending_payload_bytes, 0);
    assert_eq!(retention.snapshot().disk[0].published_pages, 0);
}
#[test]
fn record_cut_at_another_page_size_than_its_index_entry_is_a_corrupt_miss() {
    let simulation = racer_io::sim::SimOs::new();
    let env = racer_io::Env::sim(&simulation, racer_io::WorkerCtx::host());
    let f = Fixture::new(&env);
    let _ = drive(&f.reactor, f.store.open()).unwrap();
    let copy = f.copy(1, 113);
    let id = copy.ciphertext.envelope().page.clone();
    f.enqueue(copy).unwrap();
    drive(&f.reactor, f.store.writer.progress(1, &scope(&env))).unwrap();
    let index = f.store.writer.index();
    let entry = index.lookup(&id).unwrap().unwrap();
    assert_eq!(entry.page_size, racer_wire::object::PageSize::DEFAULT);
    let (_, token) = drive(
        &f.reactor,
        f.store.reader.read_with_token(&id, &scope(&env)),
    )
    .unwrap()
    .unwrap();
    // Point an entry for a smaller page size at the same record. The record
    // still decodes and its plaintext fits either size, so only the page
    // size comparison can refuse it.
    f.store.reader.invalidate(&token).unwrap();
    index
        .publish(
            id.clone(),
            catalog::IndexedPage {
                page_size: racer_wire::object::PageSize::new(64 << 10).unwrap(),
                ..entry
            },
        )
        .unwrap();
    assert!(
        drive(&f.reactor, f.store.reader.read(&id, &scope(&env)))
            .unwrap()
            .is_none()
    );
    assert_eq!(f.metrics.count(crate::telemetry::Event::CorruptMiss), 1);
    assert!(index.lookup(&id).unwrap().is_none());
}
#[test]
fn disk_observability_failed_write_and_read_do_not_credit_bytes() {
    use racer_io::sim::{Fault, SimOs};
    let simulation = SimOs::new();
    let env = racer_io::Env::sim(&simulation, racer_io::WorkerCtx::host());
    let f = Fixture::new(&env);
    let _ = drive(&f.reactor, f.store.open()).unwrap();
    let retention = f.store.writer.retention();
    f.enqueue(f.copy(1, 3)).unwrap();
    simulation.inject("write", Fault::Errno(libc::EIO)).unwrap();
    drive(&f.reactor, f.store.writer.progress(1, &scope(&env))).unwrap();
    assert_eq!(retention.snapshot().pending_payload_bytes, 0);
    assert_eq!(retention.snapshot().indexed_payload_bytes, 0);
    assert_eq!(retention.snapshot().disk[0].published_pages, 0);
    let reserved = f.segments.usage()[0].1;
    assert!(reserved > 3, "failed I/O still owns aligned record space");
    let copy = f.copy(2, 7);
    let id = copy.ciphertext.envelope().page.clone();
    f.enqueue(copy).unwrap();
    drive(&f.reactor, f.store.writer.progress(1, &scope(&env))).unwrap();
    assert_eq!(retention.snapshot().disk[0].published_payload_bytes, 7);
    simulation.inject("read", Fault::Errno(libc::EIO)).unwrap();
    assert!(
        drive(&f.reactor, f.store.reader.read(&id, &scope(&env)))
            .unwrap()
            .is_none()
    );
    assert_eq!(retention.snapshot().disk[0].read_payload_bytes, 0);
    assert_eq!(retention.snapshot().indexed_payload_bytes, 0);
    assert_eq!(retention.snapshot().disk[0].segment_evicted_pages, 0);
    assert!(
        f.segments.usage()[0].1 > reserved,
        "invalidation does not recycle record space"
    );
}
#[test]
fn second_sight_queue_owned_bias_and_pressure_discard() {
    let env = racer_io::Env::host();
    // Pending pages carry no read heat: ownership alone orders the queue.
    {
        let f = Fixture::new(&env);
        let _ = futures::executor::block_on(f.store.open()).unwrap();
        f.reactor.init().expect("queue tests require io_uring");
        let owned = f.copy(1, 113);
        let other = f.copy(2, 113);
        let owner = owned.ciphertext.envelope().page.clone();
        let id = other.ciphertext.envelope().page.clone();
        let classify = owner.clone();
        let retention = f.store.writer.retention();
        retention.set_ownership(Rc::new(move |page| page == &classify));
        f.enqueue(other).unwrap();
        f.enqueue(owned).unwrap();
        drive(&f.reactor, f.store.writer.progress(1, &scope(&env))).unwrap();
        assert!(f.store.writer.index().lookup(&owner).unwrap().is_some());
        assert!(f.store.writer.index().lookup(&id).unwrap().is_none());
        f.store.writer.discard_unsubmitted();
    }
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    let low = f.copy(1, 113);
    let high = f.copy(2, 113);
    let low_id = low.ciphertext.envelope().page.clone();
    let high_id = high.ciphertext.envelope().page.clone();
    let retention = f.store.writer.retention();
    let owner = high_id.clone();
    retention.set_ownership(Rc::new(move |page| page == &owner));
    f.enqueue(high).unwrap();
    f.enqueue(low).unwrap();
    assert!(f.store.writer.reclaim_ciphertext(None, 1) > 0);
    assert!(f.store.writer.copy_only(&low_id).unwrap().is_none());
    assert!(f.store.writer.copy_only(&high_id).unwrap().is_some());
}

#[test]
fn second_sight_full_queue_replaces_only_lower_value_unsubmitted_work() {
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    let first = f.copy(1, 113);
    let first_id = first.ciphertext.envelope().page.clone();
    let second = f.copy(2, 113);
    let second_id = second.ciphertext.envelope().page.clone();
    let preferred = f.copy(3, 113);
    let preferred_id = preferred.ciphertext.envelope().page.clone();
    let owner = preferred_id.clone();
    f.store
        .writer
        .retention()
        .set_ownership(Rc::new(move |page| page == &owner));
    f.enqueue(first).unwrap();
    f.enqueue(second).unwrap();
    f.enqueue(preferred).unwrap();
    assert!(f.store.writer.copy_only(&first_id).unwrap().is_none());
    assert!(f.store.writer.copy_only(&second_id).unwrap().is_some());
    assert!(f.store.writer.copy_only(&preferred_id).unwrap().is_some());
    assert_eq!(f.store.writer.pending_count(), 2);
    assert_eq!(f.store.writer.discarded_count(), 1);
    assert_eq!(f.enqueue(f.copy(4, 113)), Err(Error::Overloaded));
}

/// A full-queue replacement that fails after choosing its victim (here, the
/// staging reservation) leaves the victim queued.
#[test]
fn failed_full_queue_replacement_keeps_the_victim() {
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    let first = f.copy(1, 113);
    let first_id = first.ciphertext.envelope().page.clone();
    let second = f.copy(2, 113);
    let second_id = second.ciphertext.envelope().page.clone();
    let preferred = f.copy(3, 113);
    let preferred_id = preferred.ciphertext.envelope().page.clone();
    let owner = preferred_id.clone();
    f.store
        .writer
        .retention()
        .set_ownership(Rc::new(move |page| page == &owner));
    f.enqueue(first).unwrap();
    f.enqueue(second).unwrap();
    let dirty = f
        .admission
        .reserve(
            Some(&preferred.metadata.version.object.cache),
            ResourceClass::DirtyCiphertext,
            preferred.ciphertext.bytes().len(),
        )
        .unwrap();
    assert_eq!(
        f.store
            .writer
            .enqueue_reclaiming(preferred, dirty, |_| Err(Error::Overloaded)),
        Err(Error::Overloaded)
    );
    assert!(f.store.writer.copy_only(&first_id).unwrap().is_some());
    assert!(f.store.writer.copy_only(&second_id).unwrap().is_some());
    assert!(f.store.writer.copy_only(&preferred_id).unwrap().is_none());
    assert_eq!(f.store.writer.pending_count(), 2);
    assert_eq!(f.store.writer.queued_count(), 2);
    assert_eq!(f.store.writer.discarded_count(), 0);
}

/// A staging callback that reclaims a queued page (as production reclaim
/// does) must not make the full-queue replacement remove the wrong queue
/// entry: every pending page stays queued, and the queue still drains.
#[test]
fn full_queue_replacement_survives_callback_reclaim() {
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().unwrap();
    let first = f.copy(1, 113);
    let first_id = first.ciphertext.envelope().page.clone();
    let second = f.copy(2, 113);
    let preferred = f.copy(3, 113);
    let owner = preferred.ciphertext.envelope().page.clone();
    f.store
        .writer
        .retention()
        .set_ownership(Rc::new(move |page| page == &owner));
    f.enqueue(first).unwrap();
    f.enqueue(second).unwrap();
    let cache = preferred.metadata.version.object.cache.clone();
    let dirty = f
        .admission
        .reserve(
            Some(&cache),
            ResourceClass::DirtyCiphertext,
            preferred.ciphertext.bytes().len(),
        )
        .unwrap();
    let writer = &f.store.writer;
    writer
        .enqueue_reclaiming(preferred, dirty, |length| {
            // Reclaim the head of the queue, ahead of or equal to the victim.
            let head = writer.queue.borrow_mut().pop_front().unwrap();
            assert_eq!(head, first_id);
            writer.pending.borrow_mut().remove(&head);
            f.admission
                .reserve(Some(&cache), ResourceClass::Ciphertext, length)
                .map_err(Into::into)
        })
        .unwrap();
    {
        let queue = writer.queue.borrow();
        let pending = writer.pending.borrow();
        assert_eq!(queue.len(), pending.len());
        for page in pending.keys() {
            assert!(queue.contains(page), "pending page missing from queue");
        }
    }
    let request = scope(&env);
    drive(&f.reactor, writer.drain(&request)).unwrap();
    assert!(writer.is_idle());
    assert_eq!(writer.pending_count(), 0);
}

#[test]
fn second_sight_pressure_never_discards_submitted_owner() {
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor
        .init()
        .expect("submitted fence tests require io_uring");
    let copy = f.copy(1, 113);
    let id = copy.ciphertext.envelope().page.clone();
    f.enqueue(copy).unwrap();
    let request = scope(&env);
    let mut progress = f.store.writer.progress(1, &request);
    assert!(
        progress
            .as_mut()
            .poll(&mut Context::from_waker(futures::task::noop_waker_ref()))
            .is_pending()
    );
    assert_eq!(f.store.writer.queued_count(), 0);
    assert_eq!(f.store.writer.reclaim_ciphertext(None, usize::MAX), 0);
    assert_eq!(f.store.writer.discard_unsubmitted(), 0);
    assert_eq!(f.store.writer.pending_count(), 1);
    drive(&f.reactor, progress).unwrap();
    assert!(f.store.writer.index().lookup(&id).unwrap().is_some());
    assert_eq!(f.store.writer.discarded_count(), 0);
}

#[test]
fn second_sight_reclaim_scans_only_a_fixed_queue_prefix_and_makes_progress() {
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.store.configure(f.admission.clone(), 128, 128).unwrap();
    for number in 0..64 {
        f.enqueue(f.copy(number, 3)).unwrap();
    }
    let metadata = f.copy(64, 3).metadata.immutable();
    let last = crate::memory::tests::bundle_for(&f.admission, metadata);
    f.enqueue(last.copy()).unwrap();
    // Arbitrary idle-page reclamation must not walk a capacity-sized suffix.
    assert_eq!(
        f.store
            .writer
            .discard_idle_copy(last.plaintext.page(), &last.ciphertext),
        0
    );
    assert_eq!(f.store.writer.queued_count(), 65);
    let calls = Rc::new(Cell::new(0));
    let counted = calls.clone();
    f.store.writer.retention().set_ownership(Rc::new(move |_| {
        counted.set(counted.get() + 1);
        false
    }));
    // A missing cache still cannot scan beyond the inspection prefix.
    assert_eq!(
        f.store
            .writer
            .reclaim_ciphertext(Some(&CacheId("absent".into())), usize::MAX),
        0
    );
    assert_eq!(calls.get(), 0);
    assert!(f.store.writer.reclaim_ciphertext(None, usize::MAX) > 0);
    assert_eq!(calls.get(), QUEUE_RECLAIM_CANDIDATES);
    assert_eq!(f.store.writer.queued_count(), 1);
    assert_eq!(f.store.writer.discarded_count(), 64);
    // Later calls reach the untouched suffix; no queued page becomes pinned.
    assert!(
        f.store
            .writer
            .discard_idle_copy(last.plaintext.page(), &last.ciphertext)
            > 0
    );
    assert_eq!(f.store.writer.pending_count(), 0);
    assert_eq!(f.store.writer.discarded_count(), 65);
}

#[test]
fn optional_headroom_reclaim_preserves_owned_submitted_and_index_residency() {
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.store.configure(f.admission.clone(), 8, 16).unwrap();
    f.reactor.init().unwrap();
    let incoming = f.copy(9, 3).ciphertext.envelope().page.clone();
    let owner = incoming.clone();
    f.store
        .writer
        .retention()
        .set_ownership(Rc::new(move |id| id == &owner));
    let active = f.copy(1, 3);
    let active_id = active.ciphertext.envelope().page.clone();
    f.enqueue(active).unwrap();
    let request = scope(&env);
    let mut progress = f.store.writer.progress(1, &request);
    assert!(
        progress
            .as_mut()
            .poll(&mut Context::from_waker(futures::task::noop_waker_ref()))
            .is_pending()
    );
    f.enqueue(f.copy(9, 3)).unwrap();
    let optional = f.copy(2, 3);
    let optional_id = optional.ciphertext.envelope().page.clone();
    f.enqueue(optional).unwrap();
    assert_eq!(
        f.store
            .writer
            .reclaim_optional_for_owned(&active_id, None, usize::MAX, usize::MAX),
        0
    );
    assert_eq!(
        f.store
            .writer
            .reclaim_optional_for_owned(&incoming, Some(&CacheId("other".into())), 1, 1),
        0
    );
    assert_eq!(
        f.store
            .writer
            .reclaim_optional_for_owned(&incoming, None, 0, 0),
        0
    );
    assert_eq!(
        f.store
            .writer
            .reclaim_optional_for_owned(&incoming, None, 1, 1),
        1
    );
    assert!(f.store.writer.copy_only(&optional_id).unwrap().is_none());
    assert!(f.store.writer.copy_only(&incoming).unwrap().is_some());
    assert!(f.store.writer.copy_only(&active_id).unwrap().is_some());
    assert_eq!(
        f.store
            .writer
            .reclaim_optional_for_owned(&incoming, None, usize::MAX, usize::MAX),
        0
    );
    drive(&f.reactor, progress).unwrap();
    assert!(f.store.writer.index().lookup(&active_id).unwrap().is_some());
}
#[test]
fn optional_headroom_reclaim_bounds_prefix_and_stops_only_after_both_deficits() {
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.store.configure(f.admission.clone(), 128, 128).unwrap();
    let incoming = f.copy(99, 3).ciphertext.envelope().page.clone();
    let owner = incoming.clone();
    f.store
        .writer
        .retention()
        .set_ownership(Rc::new(move |page| page == &owner));
    for number in 0..65 {
        f.enqueue(f.copy(number, 3)).unwrap();
    }
    assert_eq!(
        f.store
            .writer
            .reclaim_optional_for_owned(&incoming, None, 20, 1),
        2
    );
    assert_eq!(f.store.writer.pending_count(), 63);
    for number in 65..68 {
        f.enqueue(f.copy(number, 3)).unwrap();
    }
    assert_eq!(f.store.writer.pending_count(), 66);
    assert_eq!(
        f.store
            .writer
            .reclaim_optional_for_owned(&incoming, None, usize::MAX, usize::MAX),
        64
    );
    assert_eq!(f.store.writer.pending_count(), 2);
    // Classification is current, not an immutable optional bit at enqueue.
    f.store.writer.retention().set_ownership(Rc::new(|_| true));
    assert_eq!(
        f.store
            .writer
            .reclaim_optional_for_owned(&incoming, None, usize::MAX, usize::MAX),
        0
    );
    assert_eq!(f.store.writer.pending_count(), 2);
}
pub(super) struct Directory(pub(super) PathBuf);
impl Directory {
    pub(super) fn new() -> Self {
        let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!(
                "store-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}
struct Fixture {
    metrics: crate::telemetry::Metrics,
    store: Store,
    admission: Rc<flow_control::Quotas<AdmissionPolicy>>,
    reactor: Rc<Reactor>,
    pool: BufferPool,
    segments: Rc<Segments>,
    _directory: Directory,
}
impl Fixture {
    fn new(env: &racer_io::Env) -> Self {
        Self::in_directory(env, Directory::new())
    }
    fn in_directory(env: &racer_io::Env, directory: Directory) -> Self {
        Self::assemble(env, directory, crate::test_support::availability(env))
    }
    fn assemble(
        env: &racer_io::Env,
        directory: Directory,
        availability: Rc<crate::control::Availability>,
    ) -> Self {
        let metrics = crate::telemetry::Metrics::default();
        let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
            crate::test_support::cluster::config(false).limits,
        )));
        let reactor = Rc::new(Reactor::new(admission.clone(), env));
        let pool = BufferPool::new(admission.clone());
        let index = Rc::new(catalog::Index::new(
            WorkerId(0),
            16,
            availability.clone(),
            racer_io::Clock::host(),
        ));
        let segments = Rc::new(Segments::new(32 * 1024 * 1024));
        let eviction = Rc::new(catalog::SegmentClock::new(
            index.clone(),
            segments.clone(),
            1,
        ));
        let slabs = Rc::new(crate::test_support::simulated_slab(
            Slab::new(
                directory.0.join("worker-0-slab-0.dat"),
                64 * 1024 * 1024,
                32 * 1024 * 1024,
                crate::model::PAGE_BYTES as usize + crate::store::MAX_HEADER_BYTES + 16,
            ),
            env,
        ));
        let reader = Rc::new(
            StoreReader::new(
                index.clone(),
                segments.clone(),
                slabs.clone(),
                admission.clone(),
                reactor.clone(),
                pool.clone(),
            )
            .with_metrics(metrics.clone()),
        );
        let writer = Rc::new(
            StoreWriter::new(
                index.clone(),
                segments.clone(),
                slabs,
                admission.clone(),
                reactor.clone(),
                availability,
            )
            .with_metrics(metrics.clone()),
        );
        let store = Store {
            reader,
            writer,
            checkpoint: Rc::new(super::checkpoint::Checkpointer::new(
                directory.0.clone(),
                index.clone(),
                segments.clone(),
            )),
            recovery: super::checkpoint::Recovery::new(
                directory.0.clone(),
                index,
                segments.clone(),
            ),
            eviction,
        };
        store.configure(admission.clone(), 2, 16).unwrap();
        let foreign = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
            admission.policy().limits().clone(),
        )));
        assert_eq!(
            store.configure(foreign, 2, 16),
            Err(Error::InvalidConfiguration)
        );
        Self {
            metrics,
            store,
            admission,
            reactor,
            pool,
            segments,
            _directory: directory,
        }
    }
    fn copy(&self, number: u8, length: usize) -> CiphertextCopy {
        self.copy_in(
            CacheId(crate::test_support::security::CACHE.into()),
            number,
            length,
        )
    }
    fn copy_in(&self, cache: CacheId, number: u8, length: usize) -> CiphertextCopy {
        let version = ObjectVersion {
            object: ObjectId {
                cache,
                key: CacheKey([number; 32]),
            },
            etag: StrongEtag::parse(b"\"v1\"").unwrap(),
        };
        let envelope = PageEnvelope {
            page_size: racer_wire::object::PageSize::DEFAULT,
            cipher: crate::model::PageCipher::Xaes256Gcm,
            page: PageId {
                version: version.clone(),
                number: PageNumber(0),
            },
            key_id: crate::model::key_id_from_generation(1, 1).unwrap(),
            nonce: Nonce([2; 24]),
            plaintext_length: length as u32,
            ciphertext_length: length as u32 + 16,
        };
        let reservation = self
            .admission
            .reserve(
                Some(&version.object.cache),
                ResourceClass::Ciphertext,
                length + 16,
            )
            .unwrap();
        CiphertextCopy {
            metadata: ObjectMetadata {
                content_type: None,
                version,
                length: length as u64,
                expires_at: ExpiresAt::from_system_time(std::time::UNIX_EPOCH).unwrap(),
            },
            ciphertext: self
                .pool
                .ciphertext(reservation, envelope, vec![number; length + 16])
                .unwrap(),
        }
    }
    /// Like [`Self::copy`], but with the ciphertext sealed into this worker's
    /// aligned pool, as AEAD output and TCP receives are.
    fn aligned_copy(&self, number: u8, length: usize) -> CiphertextCopy {
        let owned = self.copy(number, length);
        let envelope = owned.ciphertext.envelope().clone();
        let cache = &owned.metadata.version.object.cache;
        let capacity = self.pool.aligned_capacity(length + 16).unwrap();
        let reservation = self
            .admission
            .reserve(Some(cache), ResourceClass::Ciphertext, capacity)
            .unwrap();
        let mut buffer = self
            .pool
            .aligned_ciphertext(reservation, length + 16)
            .unwrap();
        buffer.as_mut_slice().fill(number);
        let ciphertext = self.pool.aligned_ciphertext_page(buffer, envelope).unwrap();
        CiphertextCopy {
            metadata: owned.metadata,
            ciphertext,
        }
    }
    fn enqueue(&self, copy: CiphertextCopy) -> Result<u64> {
        let dirty = self.admission.reserve(
            Some(&copy.metadata.version.object.cache),
            ResourceClass::DirtyCiphertext,
            copy.ciphertext.bytes().len(),
        )?;
        self.store.writer.enqueue(copy, dirty)
    }

    fn restart(self, env: &racer_io::Env) -> Self {
        self.restart_after(env, || {})
    }

    /// [`Self::restart`], running `between` after every old owner dropped.
    fn restart_after(self, env: &racer_io::Env, between: impl FnOnce()) -> Self {
        let Self {
            metrics,
            store,
            admission,
            reactor,
            pool,
            segments,
            _directory,
        } = self;
        assert!(store.writer.is_idle());
        assert_eq!(reactor.in_flight(), 0);
        drop((store, reactor, pool, segments, admission, metrics));
        between();
        Self::in_directory(env, _directory)
    }
    /// [`Self::restart_after`] with `availability` for the restarted store.
    fn restart_with(
        self,
        env: &racer_io::Env,
        between: impl FnOnce(),
        availability: Rc<crate::control::Availability>,
    ) -> Self {
        let Self {
            metrics,
            store,
            admission,
            reactor,
            pool,
            segments,
            _directory,
        } = self;
        assert!(store.writer.is_idle());
        assert_eq!(reactor.in_flight(), 0);
        drop((store, reactor, pool, segments, admission, metrics));
        between();
        Self::assemble(env, _directory, availability)
    }
}
fn scope(env: &racer_io::Env) -> RequestScope {
    RequestScope::on(
        &env.ctx.clock,
        RequestId([0; 16]),
        Instant::now() + Duration::from_secs(10),
    )
    .unwrap()
}

#[test]
fn storage_requires_published_cache_and_live_keys_including_restore() {
    use crate::control::Availability;
    use crate::control::Snapshot;
    use crate::control::cell::PublicationCell;
    use crate::control::for_caches;
    use crate::memory::MemoryCache;
    use crate::memory::tests::bundle_for;
    use crate::test_support::security::keys;
    use crate::test_support::security::rotation_bundle;
    use std::sync::Arc;
    let env = racer_io::Env::host();

    for mode in ["unpublished", "absent", "keyless", "available"] {
        let keys = Rc::new(keys(&env));
        let cache = CacheId(crate::test_support::security::CACHE.into());
        let availability = match mode {
            "unpublished" => Rc::new(Availability::new(
                Arc::new(PublicationCell::new(Snapshot::retention(2))),
                keys.clone(),
            )),
            "absent" => for_caches(&env, keys.clone(), vec![]),
            _ => for_caches(&env, keys.clone(), vec![cache.clone()]),
        };
        let revoke = || {
            let mut next = rotation_bundle(2, (*keys.peer_trust_roots().unwrap()).clone());
            next.cache_keys.clear();
            keys.install(next).unwrap();
        };
        if mode == "keyless" {
            revoke();
        }
        let f = Fixture::assemble(&env, Directory::new(), availability.clone());
        let memory = MemoryCache::new(f.pool.clone(), availability);
        let copy = f.copy(1, 3);
        let descriptor = copy.metadata.immutable();
        let page = bundle_for(&f.admission, descriptor.clone());
        let id = page.plaintext.page().clone();
        let index = f.store.writer.index();
        index.publish_version(descriptor.clone()).unwrap();
        if mode != "available" {
            assert!(index.version(&id.version).unwrap().is_none());
            assert_eq!(
                memory.publish(page.clone()),
                Err(if mode == "keyless" {
                    Error::MissingKey
                } else {
                    Error::Unavailable
                })
            );
            assert_eq!(
                memory.publish_ciphertext(crate::memory::UnverifiedPage {
                    copy: page.copy(),
                    disk_token: None
                }),
                Err(Error::MissingKey)
            );
            assert!(matches!(f.enqueue(copy), Err(Error::MissingKey)));
            assert_eq!(f.store.writer.pending_count(), 0);
            assert!(memory.get(&id).unwrap().is_none());
            continue;
        }
        let _ = futures::executor::block_on(f.store.open()).unwrap();
        f.reactor.init().unwrap();
        f.enqueue(copy).unwrap();
        drive(&f.reactor, f.store.writer.progress(1, &scope(&env))).unwrap();
        memory.publish(page.clone()).unwrap();
        assert!(memory.get(&id).unwrap().is_some());
        assert!(index.lookup(&id).unwrap().is_some());
        assert_eq!(index.version(&id.version).unwrap(), Some(descriptor));
        let snapshot = index.snapshot().unwrap();
        revoke();
        assert!(memory.get(&id).unwrap().is_none());
        assert!(index.lookup(&id).unwrap().is_none());
        assert_eq!(memory.publish(page.clone()), Err(Error::MissingKey));
        assert!(matches!(f.enqueue(page.copy()), Err(Error::MissingKey)));
        index.restore(snapshot).unwrap();
        assert!(index.snapshot().unwrap().entries.is_empty());
        assert!(index.snapshot().unwrap().metadata.is_empty());
        assert_eq!(page.plaintext.bytes(), &[1; 3]);
    }
}
fn drive<T>(reactor: &Reactor, future: impl Future<Output = Result<T>>) -> Result<T> {
    let mut future = std::pin::pin!(future);
    let waker = futures::task::noop_waker();
    let mut cx = Context::from_waker(&waker);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Poll::Ready(result) = future.as_mut().poll(&mut cx) {
            return result;
        }
        reactor.poll_budgeted(32)?;
        assert!(Instant::now() < deadline, "storage I/O did not complete");
        std::thread::yield_now();
    }
}
#[test]
fn concurrent_writes_reserve_distinct_extents_and_capacity_before_completion() {
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let _ = drive(&f.reactor, f.store.open()).unwrap();
    let a = f.copy(21, 4096);
    let b = f.copy(22, 4096);
    let aid = a.ciphertext.envelope().page.clone();
    let bid = b.ciphertext.envelope().page.clone();
    f.enqueue(a).unwrap();
    f.enqueue(b).unwrap();
    let scope = scope(&env);
    let mut writes = f.store.writer.progress(8, &scope);
    let mut cx = Context::from_waker(futures::task::noop_waker_ref());
    assert!(writes.as_mut().poll(&mut cx).is_pending());
    assert_eq!(f.store.writer.writes_in_flight(), 2);
    assert!(f.store.writer.index().lookup(&aid).unwrap().is_none());
    assert!(f.store.writer.index().lookup(&bid).unwrap().is_none());
    assert_eq!(drive(&f.reactor, writes).unwrap(), 2);
    let a = f.store.writer.index().lookup(&aid).unwrap().unwrap();
    let b = f.store.writer.index().lookup(&bid).unwrap().unwrap();
    assert_ne!(a.location.extent.offset(), b.location.extent.offset());
    assert!(f.store.writer.is_idle());
    for (id, expected) in [(&aid, 21), (&bid, 22)] {
        let copy = drive(&f.reactor, f.store.reader.read(id, &scope))
            .unwrap()
            .unwrap();
        assert_eq!(copy.ciphertext.bytes(), vec![expected; 4112]);
    }
}

#[test]
fn pipeline_out_of_order_failure_and_short_cqes_preserve_other_mapping() {
    use racer_io::sim::{Fault, SimOs};
    for fault in [Fault::Delay(6), Fault::Errno(libc::EIO), Fault::Short(512)] {
        let simulation = SimOs::new();
        let env = racer_io::Env::sim(&simulation, racer_io::WorkerCtx::host());
        let f = Fixture::new(&env);
        let _ = drive(&f.reactor, f.store.open()).unwrap();
        let a = f.copy(21, 4096);
        let b = f.copy(22, 4096);
        let aid = a.ciphertext.envelope().page.clone();
        let bid = b.ciphertext.envelope().page.clone();
        f.enqueue(a).unwrap();
        f.enqueue(b).unwrap();
        simulation.inject("write", fault).unwrap();
        let scope = scope(&env);
        let mut writes = f.store.writer.progress(8, &scope);
        let mut cx = Context::from_waker(std::task::Waker::noop());
        assert!(writes.as_mut().poll(&mut cx).is_pending());
        assert_eq!(f.store.writer.writes_in_flight(), 2);
        let _ = drive(&f.reactor, writes);
        assert!(f.store.writer.is_idle());
        assert!(f.store.writer.index().lookup(&bid).unwrap().is_some());
        if f.store.writer.index().lookup(&aid).unwrap().is_some() {
            let copy = drive(&f.reactor, f.store.reader.read(&aid, &scope))
                .unwrap()
                .unwrap();
            assert_eq!(copy.ciphertext.bytes(), vec![21; 4112]);
        }
        assert_eq!(f.admission.used(ResourceClass::DirtyCiphertext), 0);
    }
}
#[test]
fn second_sight_delayed_sealed_write_keeps_publication_authority() {
    use racer_io::sim::{Fault, SimOs};
    let simulation = SimOs::new();
    let env = racer_io::Env::sim(&simulation, racer_io::WorkerCtx::host());
    let f = Fixture::new(&env);
    let _ = drive(&f.reactor, f.store.open()).unwrap();
    let first = f.copy(1, 113);
    let first_id = first.ciphertext.envelope().page.clone();
    f.enqueue(first).unwrap();
    drive(&f.reactor, f.store.writer.progress(1, &scope(&env))).unwrap();
    f.store.writer.index().touch(&first_id);
    let used = f.segments.snapshot()[0].used_bytes;
    drop(
        f.segments
            .append((f.segments.segment_bytes() - used) as usize)
            .unwrap(),
    );
    let delayed = f.copy(2, 113);
    let id = delayed.ciphertext.envelope().page.clone();
    let length =
        crate::store::record_length(&delayed, f.store.writer.slabs().alignment().unwrap()).unwrap();
    drop(
        f.segments
            .append(f.segments.segment_bytes() as usize - length)
            .unwrap(),
    );
    f.enqueue(delayed).unwrap();
    simulation.inject("write", Fault::Delay(6)).unwrap();
    let request = scope(&env);
    let mut progress = f.store.writer.progress(1, &request);
    assert!(
        progress
            .as_mut()
            .poll(&mut Context::from_waker(futures::task::noop_waker_ref()))
            .is_pending()
    );
    assert_eq!(f.segments.state(SegmentId(1)), Ok(SegmentState::Sealed));
    assert!(f.store.writer.index().lookup(&id).unwrap().is_none());
    f.store.eviction.reclaim_now().unwrap();
    assert_eq!(f.segments.state(SegmentId(1)), Ok(SegmentState::Sealed));
    assert!(f.store.writer.index().lookup(&first_id).unwrap().is_none());
    drive(&f.reactor, progress).unwrap();
    assert!(f.store.writer.index().lookup(&id).unwrap().is_some());
    assert_eq!(f.store.writer.discarded_count(), 0);
}

#[test]
fn checkpoint_infeasible_budget_does_not_pause_an_inflight_writer() {
    use racer_io::sim::{Fault, SimOs};
    let simulation = SimOs::new();
    let env = racer_io::Env::sim(&simulation, racer_io::WorkerCtx::host());
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().unwrap();
    let first = f.copy(1, 113);
    let metadata = first.metadata.immutable();
    f.enqueue(first).unwrap();
    drive(&f.reactor, f.store.writer.progress(1, &scope(&env))).unwrap();
    let index = f.store.writer.index();
    index.publish_version(metadata.clone()).unwrap();
    index
        .reserve_hold(
            &metadata.version,
            1,
            racer_io::Clock::host().wall_now() + Duration::from_secs(60),
        )
        .unwrap();
    let base = super::checkpoint::snapshot_base_bytes(f.segments.count()).unwrap();
    let pages = base + super::checkpoint::snapshot_entry_bytes(&metadata);
    let descriptors = pages + super::checkpoint::snapshot_metadata_bytes(&metadata);
    let held = descriptors + super::checkpoint::HELD_RECORD_BYTES;

    let copy = f.copy(2, 113);
    let id = copy.ciphertext.envelope().page.clone();
    f.enqueue(copy).unwrap();
    simulation.inject("write", Fault::Delay(6)).unwrap();
    let request = scope(&env);
    let mut progress = f.store.writer.progress(1, &request);
    let mut cx = Context::from_waker(futures::task::noop_waker_ref());
    assert!(progress.as_mut().poll(&mut cx).is_pending());
    assert_eq!(f.store.writer.writes_in_flight(), 1);
    for budget in [0, base - 1, pages - 1, descriptors - 1, held - 1] {
        let mut snapshot = f.store.checkpoint.snapshot_incremental(budget);
        assert!(matches!(
            snapshot.as_mut().poll(&mut cx),
            Poll::Ready(Err(Error::Overloaded))
        ));
        assert!(!f.store.writer.paused.get());
        assert!(f.store.writer.waiters.borrow().is_empty());
        assert_eq!(f.store.writer.writes_in_flight(), 1);
        // Acquiring a guard proves the failed cut did not freeze the table.
        drop(f.segments.freeze().unwrap());
    }
    drive(&f.reactor, progress).unwrap();
    assert!(index.lookup(&id).unwrap().is_some());
    f.enqueue(f.copy(3, 113)).unwrap();
    assert_eq!(
        drive(&f.reactor, f.store.writer.progress(1, &scope(&env))),
        Ok(1)
    );
    assert_eq!(f.store.writer.discarded_count(), 0);
}

#[test]
fn checkpoint_exact_budget_matches_full_snapshot_with_holds() {
    use super::checkpoint::{CHECKPOINT_VERSION, CheckpointImage, encode};
    let simulation = racer_io::sim::SimOs::new();
    let env = racer_io::Env::sim(&simulation, racer_io::WorkerCtx::host());
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.enqueue(f.copy(1, 113)).unwrap();
    drive(&f.reactor, f.store.writer.progress(1, &scope(&env))).unwrap();
    let index = f.store.writer.index();
    let metadata = index.snapshot().unwrap().entries[0].1.metadata.clone();
    index.publish_version(metadata.clone()).unwrap();
    index
        .reserve_hold(
            &metadata.version,
            1,
            racer_io::Clock::host().wall_now() + Duration::from_secs(60),
        )
        .unwrap();
    let budget = super::checkpoint::snapshot_base_bytes(f.segments.count()).unwrap()
        + super::checkpoint::snapshot_entry_bytes(&metadata)
        + super::checkpoint::snapshot_metadata_bytes(&metadata)
        + super::checkpoint::HELD_RECORD_BYTES;
    assert!(matches!(
        drive(
            &f.reactor,
            f.store.checkpoint.snapshot_incremental(budget - 1)
        ),
        Err(Error::Overloaded)
    ));
    assert!(!f.store.writer.paused.get());
    let full = drive(&f.reactor, f.store.checkpoint.snapshot_shard()).unwrap();
    f.store.checkpoint.finish_snapshot();
    let incremental = drive(&f.reactor, f.store.checkpoint.snapshot_incremental(budget)).unwrap();
    // An incremental snapshot releases the writer as soon as its image is
    // copied; only segment reuse stays frozen until finish_snapshot.
    assert!(!f.store.writer.paused.get());
    let bytes = |shard| {
        encode(&CheckpointImage {
            version: CHECKPOINT_VERSION,
            page_size: racer_wire::object::PageSize::DEFAULT,
            cluster: crate::store::checkpoint::test_cluster(),
            sequence: 1,
            shards: vec![shard],
        })
        .unwrap()
    };
    // Remaining hold time differs between the two cuts by the time elapsed.
    let normalize = |mut shard: super::checkpoint::ShardImage| {
        for (_, ttl) in &mut shard.holds {
            *ttl = Duration::from_secs(60);
        }
        shard
    };
    let full = bytes(normalize(full));
    assert_eq!(bytes(normalize(incremental)), full);
    assert_eq!(full.len(), budget + 32 + 36 + 4 + 32);
    f.store.checkpoint.finish_snapshot();
    assert!(!f.store.writer.paused.get());
    drop(f.segments.freeze().unwrap());
}

#[test]
fn incremental_checkpoint_budget_thaws_and_async_publication_roundtrips() {
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let _ = drive(&f.reactor, f.store.open()).unwrap();
    f.enqueue(f.copy(1, 4096)).unwrap();
    drive(&f.reactor, f.store.writer.progress(8, &scope(&env))).unwrap();
    assert!(matches!(
        drive(&f.reactor, f.store.checkpoint.snapshot_incremental(1)),
        Err(Error::Overloaded)
    ));
    let shard = drive(
        &f.reactor,
        f.store.checkpoint.snapshot_incremental(1024 * 1024),
    )
    .unwrap();
    assert_eq!(shard.index.entries.len(), 1);
    let task = f
        .store
        .checkpoint
        .publish_async(
            crate::store::checkpoint::test_cluster(),
            vec![shard],
            f.reactor.clone(),
            scope(&env),
            7,
            1,
            1024 * 1024,
        )
        .unwrap();
    drive(&f.reactor, task).unwrap();
    f.store.checkpoint.finish_snapshot();
    let bytes = std::fs::read(f._directory.0.join("checkpoint.1")).unwrap();
    let image = super::checkpoint::decode(&bytes).unwrap();
    assert_eq!(image.sequence, 7);
    assert_eq!(image.shards[0].index.entries.len(), 1);
    let geometry = super::checkpoint::CheckpointGeometry::new(
        1024 * 1024 * 1024,
        64 * 1024 * 1024,
        16,
        Alignment::new(4096, 4096, 4096).unwrap(),
    )
    .unwrap();
    let (payload, tail) = geometry.payload_capacity(2, 65536).unwrap();
    assert_eq!(payload, 672 * 1024 * 1024);
    assert!(tail > 200 * 1024 * 1024);
}

/// An unchanged periodic cut is not rewritten; any change is.
#[test]
fn changed_publication_skips_identical_cuts_regardless_of_sequence() {
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let _ = drive(&f.reactor, f.store.open()).unwrap();
    f.enqueue(f.copy(1, 4096)).unwrap();
    drive(&f.reactor, f.store.writer.progress(8, &scope(&env))).unwrap();
    let path = f._directory.0.join("checkpoint.1");
    let publish = |sequence: u64, previous: Option<[u8; 32]>| {
        let shard = drive(
            &f.reactor,
            f.store.checkpoint.snapshot_incremental(1024 * 1024),
        )
        .unwrap();
        let task = f
            .store
            .checkpoint
            .publish_changed_async(
                crate::store::checkpoint::test_cluster(),
                vec![shard],
                f.reactor.clone(),
                scope(&env),
                sequence,
                1,
                1024 * 1024,
                previous,
            )
            .unwrap();
        let written = drive(&f.reactor, task).unwrap();
        f.store.checkpoint.finish_snapshot();
        written
    };
    let first = publish(7, None).expect("first cut is written");
    let image = super::checkpoint::decode(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(image.sequence, 7);
    // Same content under a new sequence: no I/O, the old file stays.
    std::fs::remove_file(&path).unwrap();
    assert_eq!(publish(8, Some(first)), None);
    assert!(!path.exists());
    // A stale fingerprint forces the write.
    let mut stale = first;
    stale[0] ^= 1;
    assert_eq!(publish(9, Some(stale)), Some(first));
    assert!(path.exists());
    // New content changes the fingerprint and is written.
    f.enqueue(f.copy(2, 4096)).unwrap();
    drive(&f.reactor, f.store.writer.progress(8, &scope(&env))).unwrap();
    let changed = publish(10, Some(first)).expect("changed cut is written");
    assert_ne!(changed, first);
    let image = super::checkpoint::decode(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(image.sequence, 10);
}

#[test]
fn checkpoint_preflights_segment_metadata_and_page_clones() {
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let _ = drive(&f.reactor, f.store.open()).unwrap();
    f.enqueue(f.copy(1, 4096)).unwrap();
    drive(&f.reactor, f.store.writer.progress(8, &scope(&env))).unwrap();
    let index = f.store.writer.index();
    let metadata = index.snapshot().unwrap().entries[0].1.metadata.clone();
    index.publish_version(metadata.clone()).unwrap();
    let item = super::checkpoint::snapshot_entry_bytes(&metadata);
    let descriptor = super::checkpoint::snapshot_metadata_bytes(&metadata);
    let segment_bytes = super::checkpoint::snapshot_base_bytes(f.segments.count()).unwrap();
    for budget in [
        segment_bytes - 1,
        segment_bytes + descriptor - 1,
        segment_bytes + descriptor + item - 1,
    ] {
        assert!(matches!(
            drive(&f.reactor, f.store.checkpoint.snapshot_incremental(budget)),
            Err(Error::Overloaded)
        ));
        // Failure must thaw before a subsequent cut or writer append.
        let frozen = f.segments.freeze().unwrap();
        drop(frozen);
        drop(f.segments.append(4096).unwrap());
    }
    let mut budget = descriptor - 1;
    assert!(matches!(
        index.snapshot_metadata_budgeted(&mut budget),
        Err(Error::Overloaded)
    ));
    let mut budget = item - 1;
    assert!(matches!(
        index.snapshot_pages_budgeted(0, 128, &mut budget),
        Err(Error::Overloaded)
    ));
    let image = drive(
        &f.reactor,
        f.store
            .checkpoint
            .snapshot_incremental(segment_bytes + descriptor + item),
    )
    .unwrap();
    assert_eq!(image.index.entries.len(), 1);
    assert_eq!(image.index.metadata.len(), 1);
    f.store.checkpoint.finish_snapshot();
}

#[test]
fn checkpoint_directory_startup_is_bounded_and_simulation_compatible() {
    use racer_io::sim::SimOs;
    let sim = SimOs::new();
    let env = racer_io::Env::sim(&sim, racer_io::WorkerCtx::host());
    let f = Fixture::new(&env);
    let directory = PathBuf::from("/checkpoint-new/nested");
    let checkpoint = super::checkpoint::Checkpointer::new(
        directory.clone(),
        f.store.writer.index().clone(),
        f.segments.clone(),
    );
    assert!(sim.metadata(&directory).is_err());
    drive(
        &f.reactor,
        Box::pin(checkpoint.prepare_directory(&f.reactor, &scope(&env))),
    )
    .unwrap();
    assert!(sim.metadata(&directory).is_ok());
    drive(
        &f.reactor,
        Box::pin(checkpoint.prepare_directory(&f.reactor, &scope(&env))),
    )
    .unwrap();
    let bad = super::checkpoint::Checkpointer::new(
        PathBuf::from("/checkpoint-new/../bad"),
        f.store.writer.index().clone(),
        f.segments.clone(),
    );
    assert!(
        drive(
            &f.reactor,
            Box::pin(bad.prepare_directory(&f.reactor, &scope(&env)))
        )
        .is_err()
    );
    let canceled = scope(&env);
    canceled.cancel().unwrap();
    assert_eq!(
        drive(
            &f.reactor,
            Box::pin(checkpoint.prepare_directory(&f.reactor, &canceled))
        ),
        Err(Error::Canceled)
    );
}

#[test]
fn record_round_trip_preserves_ciphertext_zeroes_padding_and_rejects_torn_header() {
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let a = Alignment::new(512, 512, 512).unwrap();
    for length in [3, crate::model::PAGE_BYTES as usize] {
        let page = f.copy(9, length);
        let disk = a
            .extent(0, crate::store::record_length(&page, a).unwrap())
            .unwrap();
        let reserve = f
            .admission
            .reserve(None, ResourceClass::Ciphertext, disk.length())
            .unwrap();
        let buffer = a.allocate(disk.length(), reserve).unwrap();
        assert_eq!(buffer.bytes().unwrap().as_ptr() as usize % a.memory(), 0);
        let mut encoded = crate::store::encode(&page, Generation(7), a, buffer).unwrap();
        let parsed = crate::store::parse(&encoded.buffer, disk).unwrap();
        assert_eq!(
            &encoded.buffer.bytes().unwrap()[parsed.ciphertext.clone()],
            page.ciphertext.bytes()
        );
        assert_eq!(parsed.header.metadata, page.metadata.immutable());
        assert!(
            encoded.buffer.bytes().unwrap()[parsed.ciphertext.end..]
                .iter()
                .all(|b| *b == 0)
        );
        assert_eq!(
            crate::store::decode(&encoded.buffer, &encoded.header).unwrap(),
            *page.ciphertext.envelope()
        );
        encoded.header.generation = Generation(8);
        assert!(crate::store::decode(&encoded.buffer, &encoded.header).is_err());
        encoded.buffer.bytes_mut().unwrap()[24] ^= 1;
        assert!(crate::store::parse(&encoded.buffer, disk).is_err());
    }
}
#[test]
fn dirty_queue_is_bounded_and_cache_removal_discards_without_io() {
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    let first = f.copy(1, 3);
    let id = first.ciphertext.envelope().page.clone();
    let ticket = f.enqueue(first.clone()).unwrap();
    assert_eq!(f.enqueue(first).unwrap(), ticket);
    f.enqueue(f.copy(2, 3)).unwrap();
    assert!(matches!(f.enqueue(f.copy(3, 3)), Err(Error::Overloaded)));
    assert_eq!(f.metrics.count(crate::telemetry::Event::DirtyDiscard), 0);
    assert!(f.store.writer.copy_only(&id).unwrap().is_some());
    f.store
        .writer
        .remove_cache(&CacheId(crate::test_support::security::CACHE.into()))
        .unwrap();
    assert_eq!(f.store.writer.pending_count(), 0);
    assert_eq!(f.admission.used(ResourceClass::DirtyCiphertext), 0);
    // Eviction alone has no permanent tombstone; production admission is the
    // current positive cache/key set, independently tested through the app.
    assert!(f.enqueue(f.copy(4, 3)).is_ok());
    assert_eq!(f.metrics.count(crate::telemetry::Event::DirtyDiscard), 2);
    assert_eq!(
        f.metrics
            .count(crate::telemetry::Event::DirtyDiscardRemoved),
        2
    );
    assert_eq!(
        f.metrics
            .count(crate::telemetry::Event::DirtyDiscardDisplaced),
        0
    );
}

#[test]
fn pipelined_progress_refills_window_until_total_or_fence() {
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().expect("storage test requires io_uring");
    let pages: Vec<_> = (1..=2).map(|i| f.copy(i, 64)).collect();
    let ids: Vec<_> = pages
        .iter()
        .map(|p| p.ciphertext.envelope().page.clone())
        .collect();
    for page in pages {
        f.enqueue(page).unwrap();
    }
    // One write in flight at a time, refilled until both persist.
    let request = scope(&env);
    let mut progress = f.store.writer.progress_pipelined(1, 8, &request);
    let mut cx = Context::from_waker(futures::task::noop_waker_ref());
    assert!(progress.as_mut().poll(&mut cx).is_pending());
    assert_eq!(f.store.writer.writes_in_flight(), 1);
    assert_eq!(drive(&f.reactor, progress).unwrap(), 2);
    for id in &ids {
        assert!(f.store.writer.index().lookup(id).unwrap().is_some());
    }
    // A refill fence limits the call to its first window.
    for i in 3..=4 {
        f.enqueue(f.copy(i, 64)).unwrap();
    }
    f.store.writer.set_refill_fence(true);
    assert_eq!(
        drive(
            &f.reactor,
            f.store.writer.progress_pipelined(1, 8, &request)
        )
        .unwrap(),
        1
    );
    assert_eq!(f.store.writer.pending_count(), 1);
    f.store.writer.set_refill_fence(false);
    // `total` bounds the call even with the fence lifted.
    f.enqueue(f.copy(5, 64)).unwrap();
    assert_eq!(
        drive(
            &f.reactor,
            f.store.writer.progress_pipelined(1, 1, &request)
        )
        .unwrap(),
        1
    );
    assert_eq!(f.store.writer.pending_count(), 1);
    assert_eq!(f.metrics.count(crate::telemetry::Event::DirtyDiscard), 0);
}

#[test]
fn incremental_snapshot_resumes_appends_but_keeps_reuse_frozen() {
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().expect("storage test requires io_uring");
    let before = f.copy(1, 64);
    let before_id = before.ciphertext.envelope().page.clone();
    f.enqueue(before).unwrap();
    let request = scope(&env);
    assert_eq!(
        drive(&f.reactor, f.store.writer.progress(1, &request)).unwrap(),
        1
    );
    let shard = drive(&f.reactor, f.store.checkpoint.snapshot_incremental(1 << 30)).unwrap();
    assert!(!f.store.writer.paused.get());
    // A write after the snapshot persists without waiting for publication.
    let after = f.copy(2, 64);
    let after_id = after.ciphertext.envelope().page.clone();
    f.enqueue(after).unwrap();
    assert_eq!(
        drive(&f.reactor, f.store.writer.progress(1, &request)).unwrap(),
        1
    );
    assert!(f.store.writer.index().lookup(&after_id).unwrap().is_some());
    // The image is the cut: it maps the earlier page only.
    let mapped: Vec<_> = shard.index.entries.iter().map(|(p, _)| p.clone()).collect();
    assert!(mapped.contains(&before_id));
    assert!(!mapped.contains(&after_id));
    // Segment reuse is still frozen, so no mapped extent can be overwritten.
    let segment = f
        .store
        .writer
        .index()
        .lookup(&before_id)
        .unwrap()
        .unwrap()
        .location
        .segment;
    assert!(f.segments.begin_evict(segment).is_err());
    assert!(f.segments.freeze().is_err());
    f.store.checkpoint.finish_snapshot();
    drop(f.segments.freeze().unwrap());
}

#[test]
fn allocator_integration_rejects_foreign_and_mismatched_writer_charges() {
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    let foreign =
        flow_control::Quotas::new(AdmissionPolicy::new(f.admission.policy().limits().clone()));
    let page = f.copy(1, 64);
    let cache = &page.metadata.version.object.cache;
    let other_cache = CacheId("other".into());
    for (owner, class, cache, amount) in [
        (&foreign, ResourceClass::DirtyCiphertext, cache, 80),
        (&*f.admission, ResourceClass::Ciphertext, cache, 80),
        (
            &*f.admission,
            ResourceClass::DirtyCiphertext,
            &other_cache,
            80,
        ),
        (&*f.admission, ResourceClass::DirtyCiphertext, cache, 79),
    ] {
        let dirty = owner.reserve(Some(cache), class, amount).unwrap();
        assert_eq!(
            f.store.writer.enqueue(page.clone(), dirty),
            Err(Error::InvalidConfiguration)
        );
        assert_eq!(f.store.writer.pending_count(), 0);
    }
    for variant in 0..4 {
        let dirty = f
            .admission
            .reserve(Some(cache), ResourceClass::DirtyCiphertext, 80)
            .unwrap();
        let result = f
            .store
            .writer
            .enqueue_reclaiming(page.clone(), dirty, |length| {
                let owner = if variant == 0 {
                    &foreign
                } else {
                    &*f.admission
                };
                let class = if variant == 1 {
                    ResourceClass::DirtyCiphertext
                } else {
                    ResourceClass::Ciphertext
                };
                let cache = if variant == 2 { &other_cache } else { cache };
                owner
                    .reserve(Some(cache), class, length - usize::from(variant == 3))
                    .map_err(Into::into)
            });
        assert_eq!(result, Err(Error::InvalidConfiguration));
        assert_eq!(f.store.writer.pending_count(), 0);
    }
    assert_eq!(foreign.used(ResourceClass::Ciphertext), 0);
    assert_eq!(f.admission.used(ResourceClass::DirtyCiphertext), 0);
    assert_eq!(f.reactor.in_flight(), 0);
    f.enqueue(page).unwrap();
    assert_eq!(f.store.writer.pending_count(), 1);
}

#[test]
fn allocator_integration_validates_reader_charges_before_submission() {
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    let page = f.copy(1, 64);
    let id = page.ciphertext.envelope().page.clone();
    let cache = &id.version.object.cache;
    let foreign =
        flow_control::Quotas::new(AdmissionPolicy::new(f.admission.policy().limits().clone()));
    let other_cache = CacheId("other".into());
    let length = f
        .store
        .writer
        .slabs()
        .alignment()
        .unwrap()
        .extent(0, 512)
        .unwrap()
        .length();
    let (lease, extent) = f.segments.append(length).unwrap();
    f.store
        .writer
        .index()
        .publish(
            id.clone(),
            catalog::IndexedPage {
                page_size: racer_wire::object::PageSize::DEFAULT,
                location: catalog::RecordLocation {
                    segment: lease.id(),
                    generation: lease.generation(),
                    extent,
                },
                metadata: page.metadata.immutable(),
                key_id: page.ciphertext.envelope().key_id,
            },
        )
        .unwrap();
    drop(lease);
    for variant in 0..4 {
        let request = scope(&env);
        let result = futures::executor::block_on(f.store.reader.read_with_token_reclaim(
            &id,
            &request,
            |amount| {
                let owner = if variant == 0 {
                    &foreign
                } else {
                    &*f.admission
                };
                let class = if variant == 1 {
                    ResourceClass::DirtyCiphertext
                } else {
                    ResourceClass::Ciphertext
                };
                let cache = if variant == 2 { &other_cache } else { cache };
                owner
                    .reserve(Some(cache), class, amount - usize::from(variant == 3))
                    .map_err(Into::into)
            },
        ));
        assert!(matches!(result, Err(Error::InvalidConfiguration)));
        assert_eq!(f.reactor.in_flight(), 0);
        assert!(f.store.writer.index().lookup(&id).unwrap().is_some());
    }
    assert_eq!(foreign.used(ResourceClass::Ciphertext), 0);
    assert_eq!(f.admission.used(ResourceClass::DirtyCiphertext), 0);
}

#[test]
fn allocator_integration_reclaims_idle_charge_before_writer_admission_retry() {
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    let page = f.copy(1, 64);
    let cache = &page.metadata.version.object.cache;
    let slab = f.store.writer.slabs();
    let length = crate::store::record_length(&page, slab.alignment().unwrap()).unwrap();
    let charge = f
        .admission
        .reserve(Some(cache), ResourceClass::Ciphertext, length)
        .unwrap();
    drop(slab.allocate(length, charge).unwrap());
    assert_eq!(slab.idle_bytes(), length);
    let pressure = f
        .admission
        .reserve(
            None,
            ResourceClass::Ciphertext,
            f.admission.limit(ResourceClass::Ciphertext)
                - f.admission.used(ResourceClass::Ciphertext),
        )
        .unwrap();
    f.enqueue(page).unwrap();
    assert_eq!(slab.idle_bytes(), 0);
    assert_eq!(f.store.writer.pending_count(), 1);
    assert_eq!(f.store.writer.discard_unsubmitted(), 1);
    drop(pressure);
    assert_eq!(f.admission.used(ResourceClass::Ciphertext), 0);
    assert_eq!(f.admission.used(ResourceClass::DirtyCiphertext), 0);
}

fn segment_images(f: &Fixture) -> Vec<(SegmentId, Generation, SegmentState, u64)> {
    f.segments
        .snapshot()
        .into_iter()
        .map(|s| (s.id, s.generation, s.state, s.used_bytes))
        .collect()
}

#[test]
fn store_open_rejects_preconfigured_mismatched_geometry() {
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let alignment = f.store.writer.slabs().open_now().unwrap();
    f.segments
        .configure(32 * 1024 * 1024, 1, alignment)
        .unwrap();
    assert_eq!(
        futures::executor::block_on(f.store.open()),
        Err(Error::InvalidConfiguration)
    );
    assert_eq!(f.segments.capacity_bytes(), 32 * 1024 * 1024);
}

#[test]
fn index_capacity_rejection_preserves_segments_and_releases_all_charges_without_io() {
    let env = racer_io::Env::host();
    let mut f = Fixture::new(&env);
    let alignment = futures::executor::block_on(f.store.open()).unwrap();
    // A writer without a configured clock must still reject safely, before I/O.
    f.store.writer = Rc::new(StoreWriter::new(
        f.store.writer.index().clone(),
        f.segments.clone(),
        f.store.writer.slabs().clone(),
        f.admission.clone(),
        f.reactor.clone(),
        crate::test_support::availability(&env),
    ));
    let index = f.store.writer.index();
    index.set_page_capacity(1).unwrap();
    // Both pages can enqueue while the one index slot is still free.
    f.enqueue(f.copy(1, 64)).unwrap();
    f.enqueue(f.copy(2, 64)).unwrap();
    assert_eq!(f.store.writer.pending_count(), 2);
    assert!(f.admission.used(ResourceClass::DirtyCiphertext) > 0);
    assert!(f.admission.used(ResourceClass::Ciphertext) > 160);

    // Seed a completed mapping to deterministically saturate the index before
    // progress, without initializing the reactor or submitting any payload I/O.
    let retained = f.copy(3, 64);
    let retained_id = retained.ciphertext.envelope().page.clone();
    let append = f
        .segments
        .append(alignment.extent(0, 512).unwrap().length())
        .unwrap();
    let location = catalog::RecordLocation {
        segment: append.0.id(),
        generation: append.0.generation(),
        extent: append.1,
    };
    index
        .publish(
            retained_id.clone(),
            catalog::IndexedPage {
                page_size: racer_wire::object::PageSize::DEFAULT,
                location: location.clone(),
                metadata: retained.metadata.immutable(),
                key_id: retained.ciphertext.envelope().key_id,
            },
        )
        .unwrap();
    drop((retained, append));
    let before = segment_images(&f);
    let request = scope(&env);
    let mut progress = f.store.writer.progress(2, &request);
    let mut cx = Context::from_waker(futures::task::noop_waker_ref());
    assert_eq!(progress.as_mut().poll(&mut cx), Poll::Ready(Ok(2)));
    drop(progress);
    assert_eq!(segment_images(&f), before);
    assert_eq!(
        index.lookup(&retained_id).unwrap().unwrap().location,
        location
    );
    assert_eq!(f.store.writer.discarded_count(), 2);
    assert_eq!(f.store.writer.pending_count(), 0);
    assert_eq!(f.store.writer.queued_count(), 0);
    assert!(f.store.writer.is_idle());
    assert_eq!(f.store.writer.writes_in_flight(), 0);
    assert_eq!(f.reactor.in_flight(), 0);
    assert_eq!(f.admission.used(ResourceClass::DirtyCiphertext), 0);
    f.store.writer.reclaim_idle_buffer();
    assert_eq!(f.admission.used(ResourceClass::Ciphertext), 0);

    assert!(matches!(f.enqueue(f.copy(4, 64)), Err(Error::Overloaded)));
    let mut malformed = f.copy(5, 64);
    malformed.metadata.length = 0;
    assert_eq!(
        crate::store::logical_length(&malformed),
        Err(Error::CorruptRecord)
    );
    // Capacity rejection precedes even header validation/length calculation.
    assert!(matches!(f.enqueue(malformed), Err(Error::Overloaded)));
    assert_eq!(segment_images(&f), before);
    assert_eq!(f.store.writer.pending_count(), 0);
    assert_eq!(f.store.writer.queued_count(), 0);
    assert_eq!(f.admission.used(ResourceClass::DirtyCiphertext), 0);
    assert_eq!(f.admission.used(ResourceClass::Ciphertext), 0);
}

#[test]
fn real_writer_rechecks_index_capacity_and_replaces_same_page_when_full() {
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().expect("storage test requires io_uring");
    let index = f.store.writer.index();
    index.set_page_capacity(1).unwrap();
    let first = f.copy(1, 64);
    let first_id = first.ciphertext.envelope().page.clone();
    let second = f.copy(2, 64);
    let second_id = second.ciphertext.envelope().page.clone();
    f.enqueue(first).unwrap();
    f.enqueue(second).unwrap();
    assert_eq!(
        f.metrics.gauge(crate::telemetry::Gauge::PendingDiskWrites),
        2
    );
    assert_eq!(f.metrics.count(crate::telemetry::Event::DiskPublication), 0);
    let request = scope(&env);
    let mut progress = f.store.writer.progress(1, &request);
    let mut cx = Context::from_waker(futures::task::noop_waker_ref());
    assert!(progress.as_mut().poll(&mut cx).is_pending());
    assert_eq!(f.store.writer.writes_in_flight(), 1);
    assert_eq!(
        futures::executor::block_on(f.store.writer.progress(1, &request)),
        Err(Error::Overloaded)
    );
    assert_eq!(drive(&f.reactor, progress).unwrap(), 1);
    let original = index.lookup(&first_id).unwrap().unwrap().location;
    assert_eq!(f.metrics.count(crate::telemetry::Event::DiskPublication), 1);
    assert_eq!(
        f.metrics.gauge(crate::telemetry::Gauge::PendingDiskWrites),
        1
    );
    // The queued page now turns over the full index and performs real I/O.
    let mut progress = f.store.writer.progress(1, &request);
    assert!(progress.as_mut().poll(&mut cx).is_pending());
    assert_eq!(drive(&f.reactor, progress).unwrap(), 1);
    assert!(index.lookup(&second_id).unwrap().is_some());
    assert!(index.lookup(&first_id).unwrap().is_none());
    assert_eq!(f.metrics.count(crate::telemetry::Event::DiskPublication), 2);
    assert_eq!(
        f.metrics.gauge(crate::telemetry::Gauge::PendingDiskWrites),
        0
    );
    assert_eq!(f.store.writer.discarded_count(), 0);
    assert!(f.store.writer.is_idle());
    assert_eq!(f.store.writer.queued_count(), 0);
    assert_eq!(f.store.writer.writes_in_flight(), 0);
    assert_eq!(f.reactor.in_flight(), 0);
    assert_eq!(f.admission.used(ResourceClass::DirtyCiphertext), 0);
    f.store.writer.reclaim_idle_buffer();
    assert_eq!(f.admission.used(ResourceClass::Ciphertext), 0);

    f.enqueue(f.copy(1, 64)).unwrap();
    assert_eq!(
        drive(&f.reactor, f.store.writer.progress(1, &request)).unwrap(),
        1
    );
    let replacement = index.lookup(&first_id).unwrap().unwrap().location;
    assert_ne!(replacement, original);
    assert_eq!(index.snapshot().unwrap().entries.len(), 1);
    let read = drive(&f.reactor, f.store.reader.read(&first_id, &request))
        .unwrap()
        .unwrap();
    assert_eq!(read.ciphertext.bytes(), &[1; 80]);
    drop(read);
    // A resident duplicate consumes neither a write nor a new publication age:
    // the publish order (and every location) is unchanged.
    let images = f.segments.snapshot();
    let publish_order = |index: &catalog::Index| {
        index
            .snapshot_pages(0, 8)
            .1
            .into_iter()
            .map(|(page, entry)| (page, entry.location))
            .collect::<Vec<_>>()
    };
    let order = publish_order(index);
    assert_eq!(f.enqueue(f.copy(1, 64)), Ok(0));
    assert_eq!(f.store.writer.pending_count(), 0);
    assert_eq!(
        drive(&f.reactor, f.store.writer.progress(1, &request)).unwrap(),
        0
    );
    assert_eq!(
        index.lookup(&first_id).unwrap().unwrap().location,
        replacement
    );
    assert_eq!(f.segments.snapshot(), images);
    assert_eq!(publish_order(index), order);
    // Once invalidated, an actual same-key replacement remains admissible.
    index.remove_if_matches(&first_id, &replacement);
    f.enqueue(f.copy(1, 64)).unwrap();
    drive(&f.reactor, f.store.writer.progress(1, &request)).unwrap();
    let latest = index.lookup(&first_id).unwrap().unwrap().location;
    assert_ne!(latest, replacement);
    index.remove_if_matches(&first_id, &replacement);
    assert_eq!(index.lookup(&first_id).unwrap().unwrap().location, latest);
    f.enqueue(f.copy(2, 64)).unwrap();
    assert_eq!(
        drive(&f.reactor, f.store.writer.progress(1, &request)).unwrap(),
        1
    );
    assert!(index.lookup(&second_id).unwrap().is_some());
    assert!(index.lookup(&first_id).unwrap().is_none());
    assert!(f.store.writer.is_idle());
    assert_eq!(f.reactor.in_flight(), 0);
    assert_eq!(f.admission.used(ResourceClass::DirtyCiphertext), 0);
    f.store.writer.reclaim_idle_buffer();
    assert_eq!(f.admission.used(ResourceClass::Ciphertext), 0);
}

#[test]
fn persistence_pressure_and_restart_preserve_only_live_pages() {
    let env = racer_io::Env::host();
    for (capacity, length) in [(1, 3), (2, 4096), (4, 65536)] {
        let f = Fixture::new(&env);
        f.store.writer.index().set_page_capacity(capacity).unwrap();
        let _ = drive(&f.reactor, f.store.open()).unwrap();
        let request = scope(&env);
        let mut expected = Vec::new();
        for number in 1..=6 {
            let page = f.copy(number, length);
            expected.push(page.ciphertext.envelope().page.clone());
            f.enqueue(page).unwrap();
            drive(&f.reactor, f.store.writer.progress(8, &request)).unwrap();
            let copy = drive(
                &f.reactor,
                f.store.reader.read(expected.last().unwrap(), &request),
            )
            .unwrap()
            .unwrap();
            assert_eq!(copy.ciphertext.bytes(), vec![number; length + 16]);
        }
        let live: Vec<_> = expected
            .iter()
            .map(|id| {
                drive(&f.reactor, f.store.reader.read(id, &request))
                    .unwrap()
                    .is_some()
            })
            .collect();
        assert!(live.iter().filter(|&&present| present).count() <= capacity);
        assert!(live.last().copied().unwrap());
        let image = drive(&f.reactor, f.store.checkpoint.snapshot_shard()).unwrap();
        drive(
            &f.reactor,
            f.store
                .checkpoint
                .publish(&env, crate::store::checkpoint::test_cluster(), vec![image]),
        )
        .unwrap();
        f.store.checkpoint.finish_snapshot();
        assert_eq!(f.admission.used(ResourceClass::DirtyCiphertext), 0);

        // Drop every old component, then reopen the same actual slab/checkpoint files.
        let f = f.restart(&env);
        // Ring teardown may release the kernel's final file reference after the
        // userspace owners drop. Bound the wait for the exclusive slab lock;
        // an actual leaked owner must still fail the restart scenario.
        let unlock_deadline = Instant::now() + Duration::from_secs(2);
        let alignment = loop {
            match drive(&f.reactor, f.store.open()) {
                Ok(alignment) => break alignment,
                Err(Error::Unavailable) if Instant::now() < unlock_deadline => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                result => panic!("slab did not reopen after owner teardown: {result:?}"),
            }
        };
        let image = drive(&f.reactor, f.store.recovery.load(&env, alignment))
            .unwrap()
            .unwrap();
        drive(
            &f.reactor,
            f.store
                .recovery
                .install_shard(image.shards.into_iter().next()),
        )
        .unwrap();
        for (index, id) in expected.iter().enumerate() {
            let copy = drive(&f.reactor, f.store.reader.read(id, &request)).unwrap();
            assert_eq!(copy.is_some(), live[index]);
            if let Some(copy) = copy {
                assert_eq!(copy.ciphertext.bytes(), vec![index as u8 + 1; length + 16]);
                assert_eq!(copy.ciphertext.envelope().page, *id);
            }
        }
    }
}

#[test]
fn real_direct_slab_roundtrip_checkpoint_and_corruption_miss() {
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let alignment = futures::executor::block_on(f.store.open())
        .expect("test filesystem must support O_DIRECT and STATX_DIOALIGN");
    f.reactor.init().expect("storage test requires io_uring");
    let page = f.copy(3, 23);
    let id = page.ciphertext.envelope().page.clone();
    f.enqueue(page.clone()).unwrap();
    assert!(f.store.writer.index().lookup(&id).unwrap().is_none());
    let request = scope(&env);
    assert_eq!(
        drive(&f.reactor, f.store.writer.progress(1, &request)).unwrap(),
        1
    );
    let (read, token) = drive(&f.reactor, f.store.reader.read_with_token(&id, &request))
        .unwrap()
        .unwrap();
    assert_eq!(read.ciphertext.bytes(), page.ciphertext.bytes());
    assert_eq!(read.ciphertext.envelope(), page.ciphertext.envelope());
    let image = futures::executor::block_on(f.store.checkpoint.snapshot_shard()).unwrap();
    futures::executor::block_on(f.store.checkpoint.publish(
        &env,
        crate::store::checkpoint::test_cluster(),
        vec![image],
    ))
    .unwrap();
    f.store.checkpoint.finish_snapshot();
    let loaded = futures::executor::block_on(f.store.recovery.load(&env, alignment))
        .unwrap()
        .unwrap();
    futures::executor::block_on(
        f.store
            .recovery
            .install_shard(loaded.shards.into_iter().next()),
    )
    .unwrap();
    assert!(
        drive(&f.reactor, f.store.reader.read(&id, &request))
            .unwrap()
            .is_some()
    );
    let location = f
        .store
        .writer
        .index()
        .lookup(&id)
        .unwrap()
        .unwrap()
        .location;
    let damaged = f
        .store
        .writer
        .slabs()
        .allocate(
            location.extent.length(),
            f.admission
                .reserve(None, ResourceClass::Ciphertext, location.extent.length())
                .unwrap(),
        )
        .unwrap();
    let lease = f.store.writer.lease(&location).unwrap();
    let _ = drive(
        &f.reactor,
        f.store
            .writer
            .slabs()
            .write(&f.reactor, location.extent, damaged, lease, &request),
    )
    .unwrap();
    assert!(
        drive(&f.reactor, f.store.reader.read(&id, &request))
            .unwrap()
            .is_none()
    );
    assert!(f.store.writer.index().lookup(&id).unwrap().is_none());
    f.store.reader.invalidate(&token).unwrap();
    assert!(
        drive(&f.reactor, f.store.reader.read(&id, &request))
            .unwrap()
            .is_none()
    );
    assert_eq!(f.admission.used(ResourceClass::DirtyCiphertext), 0);
    assert_eq!(f.metrics.count(crate::telemetry::Event::CorruptMiss), 1);
}

#[test]
fn other_format_version_and_unknown_cipher_records_are_cache_misses() {
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().unwrap();
    let page = f.copy(3, 23);
    let id = page.ciphertext.envelope().page.clone();
    let request = scope(&env);
    for other_version in [true, false] {
        f.enqueue(page.clone()).unwrap();
        drive(&f.reactor, f.store.writer.progress(1, &request)).unwrap();
        let location = f
            .store
            .writer
            .index()
            .lookup(&id)
            .unwrap()
            .unwrap()
            .location;
        let staging = f
            .store
            .writer
            .slabs()
            .allocate(
                location.extent.length(),
                f.admission
                    .reserve(None, ResourceClass::Ciphertext, location.extent.length())
                    .unwrap(),
            )
            .unwrap();
        let lease = f.store.writer.lease(&location).unwrap();
        let mut stored = drive(
            &f.reactor,
            f.store
                .writer
                .slabs()
                .read(&f.reactor, location.extent, staging, lease, &request),
        )
        .unwrap();
        let bytes = stored.bytes_mut().unwrap();
        let header_len = real_header_end(bytes);
        let cipher_offset = header_len - 36;
        if other_version {
            // A well-formed record from another format version.
            bytes[8..12].copy_from_slice(&(FORMAT_VERSION + 1).to_le_bytes());
        } else {
            bytes[cipher_offset..cipher_offset + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        }
        let digest_end = header_len - 32;
        let digest = Sha256::digest(&bytes[..digest_end]);
        bytes[digest_end..digest_end + 32].copy_from_slice(&digest);
        assert!(matches!(
            super::parse(&stored, location.extent),
            Err(Error::CorruptRecord)
        ));
        let lease = f.store.writer.lease(&location).unwrap();
        let _ = drive(
            &f.reactor,
            f.store
                .writer
                .slabs()
                .write(&f.reactor, location.extent, stored, lease, &request),
        )
        .unwrap();
        assert!(
            drive(&f.reactor, f.store.reader.read(&id, &request))
                .unwrap()
                .is_none()
        );
        assert!(f.store.writer.index().lookup(&id).unwrap().is_none());
        assert_eq!(
            f.metrics.count(crate::telemetry::Event::CorruptMiss),
            u64::from(!other_version)
        );
    }
}

#[test]
fn stored_payload_and_tag_corruption_reach_the_reader_for_tag_check() {
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().unwrap();
    let page = f.copy(3, 23);
    let id = page.ciphertext.envelope().page.clone();
    let request = scope(&env);
    for corrupt_tag in [false, true] {
        f.enqueue(page.clone()).unwrap();
        drive(&f.reactor, f.store.writer.progress(1, &request)).unwrap();
        let location = f
            .store
            .writer
            .index()
            .lookup(&id)
            .unwrap()
            .unwrap()
            .location;
        let staging = f
            .store
            .writer
            .slabs()
            .allocate(
                location.extent.length(),
                f.admission
                    .reserve(None, ResourceClass::Ciphertext, location.extent.length())
                    .unwrap(),
            )
            .unwrap();
        let lease = f.store.writer.lease(&location).unwrap();
        let mut stored = drive(
            &f.reactor,
            f.store
                .writer
                .slabs()
                .read(&f.reactor, location.extent, staging, lease, &request),
        )
        .unwrap();
        let parsed = super::parse(&stored, location.extent).unwrap();
        assert_eq!(parsed.header.format_version, super::FORMAT_VERSION);
        let offset = if corrupt_tag {
            parsed.ciphertext.end - 1
        } else {
            parsed.ciphertext.start
        };
        stored.bytes_mut().unwrap()[offset] ^= 1;
        let lease = f.store.writer.lease(&location).unwrap();
        let _ = drive(
            &f.reactor,
            f.store
                .writer
                .slabs()
                .write(&f.reactor, location.extent, stored, lease, &request),
        )
        .unwrap();
        let (read, token) = drive(&f.reactor, f.store.reader.read_with_token(&id, &request))
            .unwrap()
            .unwrap();
        // The store returns the corrupt bytes unchanged; the crypto worker's
        // tag check at the fill boundary rejects them before AEAD can publish
        // plaintext.
        let index = offset - parsed.ciphertext.start;
        let mut expected = page.ciphertext.bytes().to_vec();
        expected[index] ^= 1;
        assert_eq!(read.ciphertext.bytes(), &expected[..]);
        f.store.reader.invalidate(&token).unwrap();
        assert!(f.store.writer.index().lookup(&id).unwrap().is_none());
    }
    assert_eq!(f.admission.used(ResourceClass::DirtyCiphertext), 0);
}

#[test]
fn abandoned_write_retains_kernel_lease_and_cannot_publish() {
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().unwrap();
    let page = f.copy(1, 64);
    let id = page.ciphertext.envelope().page.clone();
    f.enqueue(page).unwrap();
    let request = scope(&env);
    let mut operation = f.store.writer.progress(1, &request);
    let waker = futures::task::noop_waker();
    let mut cx = Context::from_waker(&waker);
    assert!(operation.as_mut().poll(&mut cx).is_pending());
    assert!(f.reactor.in_flight() > 0);
    drop(operation);
    assert!(f.store.writer.index().lookup(&id).unwrap().is_none());
    assert_eq!(f.metrics.count(crate::telemetry::Event::DirtyDiscard), 1);
    assert_eq!(f.store.writer.pending_count(), 0);
    assert_eq!(
        f.metrics.gauge(crate::telemetry::Gauge::PendingDiskWrites),
        0
    );
    assert_eq!(f.metrics.count(crate::telemetry::Event::DiskPublication), 0);
    assert!(f.admission.used(ResourceClass::Ciphertext) > 0);
    assert!(!f.store.writer.is_idle());
    assert_eq!(f.store.writer.writes_in_flight(), 1);
    let deadline = Instant::now() + Duration::from_secs(10);
    while f.reactor.in_flight() != 0 {
        f.reactor.poll_budgeted(32).unwrap();
        assert!(Instant::now() < deadline);
    }
    f.store.writer.reclaim_idle_buffer();
    assert_eq!(f.admission.used(ResourceClass::Ciphertext), 0);
    assert!(f.store.writer.is_idle());
    assert!(f.store.writer.index().lookup(&id).unwrap().is_none());
}

#[test]
fn cache_removal_during_write_fences_late_publication() {
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().unwrap();
    let page = f.copy(1, 64);
    let id = page.ciphertext.envelope().page.clone();
    f.enqueue(page).unwrap();
    let request = scope(&env);
    let mut operation = f.store.writer.progress(1, &request);
    let waker = futures::task::noop_waker();
    let mut cx = Context::from_waker(&waker);
    assert!(operation.as_mut().poll(&mut cx).is_pending());
    f.store
        .writer
        .remove_cache(&CacheId(crate::test_support::security::CACHE.into()))
        .unwrap();
    // Reinsert the same immutable page while the original submitted write still
    // owns its segment/buffer. The old completion cannot publish or remove it.
    let replacement = f.enqueue(f.copy(1, 64)).unwrap();
    assert!(replacement > 1);
    drive(&f.reactor, operation).unwrap();
    assert!(f.store.writer.index().lookup(&id).unwrap().is_none());
    assert_eq!(f.store.writer.pending_count(), 1);
    assert_eq!(
        f.metrics.gauge(crate::telemetry::Gauge::PendingDiskWrites),
        1
    );
    assert_eq!(f.metrics.count(crate::telemetry::Event::DiskPublication), 0);
    drive(&f.reactor, f.store.writer.progress(1, &request)).unwrap();
    assert_eq!(
        f.metrics.gauge(crate::telemetry::Gauge::PendingDiskWrites),
        0
    );
    assert_eq!(f.metrics.count(crate::telemetry::Event::DiskPublication), 1);
    assert!(f.store.writer.index().lookup(&id).unwrap().is_some());
    assert_eq!(f.store.writer.pending_count(), 0);
    assert_eq!(f.admission.used(ResourceClass::DirtyCiphertext), 0);
}

#[test]
fn sustained_rotation_reclaims_history_and_fences_held_pages_and_write_completions() {
    use crate::control::for_caches;
    use crate::memory::MemoryCache;
    use crate::memory::tests::bundle_for;
    use crate::test_support::security::keys;
    use crate::test_support::security::rotation_bundle;
    use racer_crypto::identity::KeyPurpose;
    use std::sync::Arc;
    let env = racer_io::Env::host();
    let keys = Rc::new(keys(&env));
    let roots = (*keys.peer_trust_roots().unwrap()).clone();
    let cache = CacheId(crate::test_support::security::CACHE.into());
    let availability = for_caches(&env, keys.clone(), vec![cache.clone()]);
    let f = Fixture::assemble(&env, Directory::new(), availability.clone());
    let memory = MemoryCache::new(f.pool.clone(), availability);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().unwrap();
    let mut descriptor = f.copy(1, 3).metadata.immutable();
    descriptor.version.object.cache = cache.clone();
    let late = bundle_for(&f.admission, descriptor.clone());
    memory.publish(late.clone()).unwrap();
    let request = RequestScope::host(
        RequestId([0; 16]),
        Instant::now() + Duration::from_secs(300),
    )
    .unwrap();
    // More than the former writer limit, and twice as many keyring retirements.
    // Lookups and writer progress consult current availability without eager eviction.
    for generation in 2..=65539 {
        let lease = keys.active(&cache, KeyPurpose::Page).unwrap();
        let old = lease.reference().clone();
        let mut page = bundle_for(&f.admission, descriptor.clone());
        Arc::get_mut(&mut page.ciphertext.inner)
            .unwrap()
            .envelope
            .key_id = old.id;
        memory.publish(page.clone()).unwrap();
        f.enqueue(page.copy()).unwrap();
        let mut write = if generation == 2 {
            let mut operation = f.store.writer.progress(1, &request);
            assert!(
                operation
                    .as_mut()
                    .poll(&mut Context::from_waker(futures::task::noop_waker_ref()))
                    .is_pending()
            );
            Some(operation)
        } else {
            None
        };
        keys.install(rotation_bundle(generation, roots.clone()))
            .unwrap();
        assert!(memory.get(page.plaintext.page()).unwrap().is_none());
        assert!(
            f.store
                .writer
                .copy_only(page.plaintext.page())
                .unwrap()
                .is_none()
        );
        assert_eq!(memory.publish(page.clone()), Err(Error::MissingKey));
        assert!(matches!(f.enqueue(page.copy()), Err(Error::MissingKey)));
        assert!(keys.lease(Some(&cache), old.id, KeyPurpose::Page).is_err());
        assert_eq!(lease.id(), old.id);
        let mut sealed = [0; 19];
        lease
            .seal_page(
                &cache,
                &crate::test_support::test_vector([1; 24]),
                b"retained",
                b"abc",
                &mut sealed,
            )
            .unwrap();
        let mut opened = [0; 3];
        lease
            .open_page(
                &cache,
                old.id,
                &crate::test_support::test_vector([1; 24]),
                b"retained",
                &sealed,
                &mut opened,
            )
            .unwrap();
        assert_eq!(&opened, b"abc");
        assert_eq!(page.plaintext.bytes(), &[1; 3]);
        if let Some(operation) = write.take() {
            assert!(f.store.writer.writes_in_flight() > 0);
            assert!(f.admission.used(ResourceClass::DirtyCiphertext) > 0);
            drive(&f.reactor, operation).unwrap();
            assert!(
                f.store
                    .writer
                    .index()
                    .lookup(page.plaintext.page())
                    .unwrap()
                    .is_none()
            );
        } else {
            // Unsubmitted stale copies are discarded without issuing a write.
            assert_eq!(
                drive(&f.reactor, f.store.writer.progress(1, &request)),
                Ok(0)
            );
        }
        assert_eq!(f.store.writer.pending_count(), 0);
        assert_eq!(f.admission.used(ResourceClass::DirtyCiphertext), 0);
        drop(lease);
    }
    assert_eq!(memory.publish(late.clone()), Err(Error::MissingKey));
    assert!(matches!(f.enqueue(late.copy()), Err(Error::MissingKey)));
    // Current keys still publish after all old limits have been exceeded.
    let mut page = bundle_for(&f.admission, descriptor);
    Arc::get_mut(&mut page.ciphertext.inner)
        .unwrap()
        .envelope
        .key_id = keys.active(&cache, KeyPurpose::Page).unwrap().id();
    memory.publish(page.clone()).unwrap();
    f.enqueue(page.copy()).unwrap();
    drive(&f.reactor, f.store.writer.progress(1, &request)).unwrap();
    assert!(
        f.store
            .writer
            .index()
            .lookup(page.plaintext.page())
            .unwrap()
            .is_some()
    );
}

#[test]
fn truncated_payload_is_a_miss_and_write_failure_releases_dirty_accounting() {
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().unwrap();
    let request = scope(&env);
    let page = f.copy(7, 64);
    let id = page.ciphertext.envelope().page.clone();
    f.enqueue(page).unwrap();
    drive(&f.reactor, f.store.writer.progress(1, &request)).unwrap();
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(f._directory.0.join("worker-0-slab-0.dat"))
        .unwrap();
    file.set_len(0).unwrap();
    assert!(
        drive(&f.reactor, f.store.reader.read(&id, &request))
            .unwrap()
            .is_none()
    );
    assert!(f.store.writer.index().lookup(&id).unwrap().is_none());
    let page = f.copy(8, 64);
    f.enqueue(page).unwrap();
    request.cancel().unwrap();
    assert_eq!(
        drive(&f.reactor, f.store.writer.progress(1, &request)).unwrap(),
        0
    );
    assert_eq!(f.store.writer.pending_count(), 0);
    assert_eq!(f.admission.used(ResourceClass::DirtyCiphertext), 0);
}

#[test]
fn stopped_admission_drains_two_accepted_copies_with_no_spare_ciphertext_quota() {
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().unwrap();
    let first = f.copy(1, 64);
    let first_id = first.ciphertext.envelope().page.clone();
    let second = f.copy(2, 64);
    let second_id = second.ciphertext.envelope().page.clone();
    f.enqueue(first).unwrap();
    f.enqueue(second).unwrap();
    let used = f.admission.used(ResourceClass::Ciphertext);
    assert!(
        used > 160,
        "both accepted writes must already own padded staging quota"
    );
    let pressure = f
        .admission
        .reserve(
            None,
            ResourceClass::Ciphertext,
            f.admission.limit(ResourceClass::Ciphertext) - used,
        )
        .unwrap();
    f.admission.stop();
    assert!(
        f.admission
            .reserve(None, ResourceClass::Ciphertext, 512)
            .is_err()
    );
    let request = scope(&env);
    drive(&f.reactor, f.store.writer.drain(&request)).unwrap();
    assert!(f.store.writer.index().lookup(&first_id).unwrap().is_some());
    assert!(f.store.writer.index().lookup(&second_id).unwrap().is_some());
    assert!(f.store.writer.is_idle());
    assert_eq!(f.store.writer.writes_in_flight(), 0);
    assert_eq!(f.reactor.in_flight(), 0);
    assert_eq!(f.admission.used(ResourceClass::DirtyCiphertext), 0);
    drop(pressure);
    assert_eq!(f.admission.used(ResourceClass::Ciphertext), 0);
}

#[test]
fn staging_pressure_rejects_before_queue_acceptance_and_preserves_accepted_work() {
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().unwrap();
    let first = f.copy(1, 64);
    let second = f.copy(2, 64);
    f.enqueue(first).unwrap();
    let pressure = f
        .admission
        .reserve(
            None,
            ResourceClass::Ciphertext,
            f.admission.limit(ResourceClass::Ciphertext)
                - f.admission.used(ResourceClass::Ciphertext),
        )
        .unwrap();
    assert!(matches!(f.enqueue(second), Err(Error::Overloaded)));
    assert_eq!(f.store.writer.pending_count(), 1);
    f.admission.stop();
    drive(&f.reactor, f.store.writer.drain(&scope(&env))).unwrap();
    assert!(f.store.writer.is_idle());
    assert_eq!(f.admission.used(ResourceClass::DirtyCiphertext), 0);
    drop(pressure);
    assert_eq!(f.admission.used(ResourceClass::Ciphertext), 0);
}

#[test]
fn shutdown_deadline_discards_second_copy_and_fences_submitted_first_copy() {
    use racer_io::sim::{Fault, SimOs};
    // A submitted write races the shutdown cancel on a real device. When the
    // write completes before the cancel is processed, the reactor delivers
    // that success anyway (`Reactor::poll_op`), so the writer legitimately
    // publishes it and the index is not empty. Delay the write in the
    // simulated kernel so cancellation deterministically wins and the
    // expected index state is exact.
    let simulation = SimOs::new();
    let env = racer_io::Env::sim(&simulation, racer_io::WorkerCtx::host());
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().unwrap();
    simulation.inject("write", Fault::Delay(6)).unwrap();
    f.enqueue(f.copy(1, 64)).unwrap();
    f.enqueue(f.copy(2, 64)).unwrap();
    f.admission.stop();
    let request = scope(&env);
    let mut write = f.store.writer.progress(1, &request);
    let mut cx = Context::from_waker(futures::task::noop_waker_ref());
    assert!(write.as_mut().poll(&mut cx).is_pending());
    assert_eq!(f.store.writer.queued_count(), 1);
    assert_eq!(f.store.writer.writes_in_flight(), 1);
    let expired =
        RequestScope::host(RequestId([9; 16]), Instant::now() - Duration::from_secs(1)).unwrap();
    let mut drain = f.store.writer.drain(&expired);
    assert!(drain.as_mut().poll(&mut cx).is_pending());
    assert_eq!(f.store.writer.queued_count(), 0);
    assert_eq!(f.store.writer.pending_count(), 1);
    assert!(!f.store.writer.is_idle());
    assert!(f.admission.used(ResourceClass::DirtyCiphertext) > 0);
    let submitted = &f.segments;
    let mut snapshot = submitted.snapshot();
    snapshot[0].state = SegmentState::Sealed;
    // Active segment leases prohibit restore/reuse even though queued work is gone.
    assert!(submitted.restore(snapshot).is_err());
    drive(&f.reactor, write).unwrap();
    drive(&f.reactor, drain).unwrap();
    assert!(f.store.writer.is_idle());
    assert_eq!(f.reactor.in_flight(), 0);
    assert_eq!(f.admission.used(ResourceClass::DirtyCiphertext), 0);
    assert_eq!(f.admission.used(ResourceClass::Ciphertext), 0);
    assert!(
        f.store
            .writer
            .index()
            .snapshot()
            .unwrap()
            .entries
            .is_empty()
    );
}

#[test]
fn incremental_ciphertext_reclamation_preserves_submitted_fence_and_remaining_queue() {
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    f.store.configure(f.admission.clone(), 3, 16).unwrap();
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().unwrap();
    f.enqueue(f.copy(1, 64)).unwrap();
    f.enqueue(f.copy(2, 64)).unwrap();
    f.enqueue(f.copy(3, 64)).unwrap();
    let request = scope(&env);
    let mut write = f.store.writer.progress(1, &request);
    let mut cx = Context::from_waker(futures::task::noop_waker_ref());
    assert!(write.as_mut().poll(&mut cx).is_pending());
    assert_eq!(f.store.writer.writes_in_flight(), 1);
    let before = f.admission.used(ResourceClass::Ciphertext);
    let released = f.store.writer.reclaim_ciphertext(
        Some(&CacheId(crate::test_support::security::CACHE.into())),
        1,
    );
    assert!(released > 0);
    assert_eq!(
        before - f.admission.used(ResourceClass::Ciphertext),
        released
    );
    assert_eq!(f.store.writer.discarded_count(), 1);
    assert_eq!(f.store.writer.queued_count(), 1);
    assert_eq!(f.store.writer.pending_count(), 2);
    assert_eq!(f.store.writer.writes_in_flight(), 1);
    assert!(!f.store.writer.is_idle());
    drive(&f.reactor, write).unwrap();
    drive(&f.reactor, f.store.writer.drain(&request)).unwrap();
    assert_eq!(f.store.writer.index().snapshot().unwrap().entries.len(), 2);
    assert_eq!(f.admission.used(ResourceClass::Ciphertext), 0);
    assert_eq!(f.admission.used(ResourceClass::DirtyCiphertext), 0);
}

#[test]
fn disk_read_reclaims_exact_staging_and_decode_charges_without_flushing_queue() {
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().unwrap();
    let copy = f.copy(1, 64);
    let id = copy.ciphertext.envelope().page.clone();
    f.enqueue(copy).unwrap();
    let request = scope(&env);
    drive(&f.reactor, f.store.writer.progress(1, &request)).unwrap();
    let disk_bytes = f
        .store
        .writer
        .index()
        .lookup(&id)
        .unwrap()
        .unwrap()
        .location
        .extent
        .length();
    f.enqueue(f.copy(2, 64)).unwrap();
    let last = f.copy(3, 64);
    let last_id = last.ciphertext.envelope().page.clone();
    f.enqueue(last).unwrap();
    let _pressure = f
        .admission
        .reserve(
            None,
            ResourceClass::Ciphertext,
            f.admission.limit(ResourceClass::Ciphertext)
                - f.admission.used(ResourceClass::Ciphertext),
        )
        .unwrap();
    let allocations = std::cell::RefCell::new(Vec::new());
    let (read, _) = drive(
        &f.reactor,
        f.store
            .reader
            .read_with_token_reclaim(&id, &request, |amount| {
                allocations.borrow_mut().push(amount);
                match f
                    .admission
                    .reserve(
                        Some(&id.version.object.cache),
                        ResourceClass::Ciphertext,
                        amount,
                    )
                    .map_err(Error::from)
                {
                    Err(Error::Overloaded) => {
                        let (cache, bytes) = f
                            .admission
                            .reclamation(
                                &id.version.object.cache,
                                ResourceClass::Ciphertext,
                                amount,
                            )
                            .unwrap();
                        f.store.writer.reclaim_ciphertext(cache.as_ref(), bytes);
                        f.admission
                            .reserve(
                                Some(&id.version.object.cache),
                                ResourceClass::Ciphertext,
                                amount,
                            )
                            .map_err(Into::into)
                    }
                    result => result,
                }
            }),
    )
    .unwrap()
    .unwrap();
    assert_eq!(*allocations.borrow(), [disk_bytes]);
    assert_eq!(read.ciphertext.bytes(), &[1; 80]);
    assert_eq!(f.store.writer.discarded_count(), 0);
    assert_eq!(f.store.writer.queued_count(), 2);
    assert!(f.store.writer.copy_only(&last_id).unwrap().is_some());
}

#[test]
fn unreclaimable_segment_pressure_discards_copies_without_fatal_progress_error() {
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().unwrap();
    f.enqueue(f.copy(1, 64)).unwrap();
    f.enqueue(f.copy(2, 64)).unwrap();
    let segments = &f.segments;
    let first = segments.append(32 * 1024 * 1024).unwrap();
    let second = segments.append(32 * 1024 * 1024).unwrap();
    f.admission.stop();
    assert_eq!(
        drive(&f.reactor, f.store.writer.progress(2, &scope(&env))).unwrap(),
        2
    );
    assert_eq!(f.store.writer.discarded_count(), 2);
    assert!(f.store.writer.is_idle());
    assert_eq!(f.admission.used(ResourceClass::DirtyCiphertext), 0);
    f.store.writer.reclaim_idle_buffer();
    assert_eq!(f.admission.used(ResourceClass::Ciphertext), 0);
    assert!(segments.recycle(SegmentId(0)).is_err());
    drop((first, second));
    segments.recycle(SegmentId(0)).unwrap();
}

#[test]
fn actual_enospc_completion_discards_both_writes_and_drains() {
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().unwrap();
    f.enqueue(f.copy(1, 64)).unwrap();
    f.enqueue(f.copy(2, 64)).unwrap();
    // Real kernel ENOSPC from /dev/full, substituted only as the test fault target.
    // Production slab open remains exclusively O_DIRECT with no fallback.
    f.store
        .writer
        .slabs()
        .replace_file_for_test(
            std::fs::OpenOptions::new()
                .write(true)
                .open("/dev/full")
                .unwrap(),
        )
        .unwrap();
    f.admission.stop();
    drive(&f.reactor, f.store.writer.drain(&scope(&env))).unwrap();
    assert_eq!(f.store.writer.discarded_count(), 2);
    assert_eq!(
        f.metrics
            .count(crate::telemetry::Event::DirtyDiscardWriteFailedNoSpace),
        2
    );
    assert!(f.store.writer.is_idle());
    assert!(
        f.store
            .writer
            .index()
            .snapshot()
            .unwrap()
            .entries
            .is_empty()
    );
    assert_eq!(f.admission.used(ResourceClass::DirtyCiphertext), 0);
    assert_eq!(f.admission.used(ResourceClass::Ciphertext), 0);
    assert_eq!(f.reactor.in_flight(), 0);
}

#[test]
fn fill_accepted_before_stop_can_transfer_dirty_ownership_during_drain() {
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().unwrap();
    let page = f.copy(1, 64);
    let id = page.ciphertext.envelope().page.clone();
    let dirty = f
        .admission
        .reserve(
            Some(&page.metadata.version.object.cache),
            ResourceClass::DirtyCiphertext,
            page.ciphertext.bytes().len(),
        )
        .unwrap();
    f.admission.stop();
    f.store.writer.enqueue(page, dirty).unwrap();
    drive(&f.reactor, f.store.writer.drain(&scope(&env))).unwrap();
    assert!(f.store.writer.index().lookup(&id).unwrap().is_some());
    assert!(f.store.writer.is_idle());
}

#[test]
fn registered_fill_accepted_before_stop_persists_during_drain() {
    use crate::rdma::links::tests::{link_up, receive_registered, world};
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().unwrap();
    let mut page = f.copy(1, 64);
    let id = page.ciphertext.envelope().page.clone();
    let cache = page.metadata.version.object.cache.clone();
    let mut w = world();
    let env = w.env.clone();
    link_up(&env, &mut w);
    let received = receive_registered(&env, &mut w, &page.ciphertext);
    let length = received.len();
    let reservation = f
        .admission
        .reserve(Some(&cache), ResourceClass::Ciphertext, length)
        .unwrap();
    page.ciphertext = crate::memory::BufferPool::new(f.admission.clone())
        .registered_ciphertext(reservation, page.ciphertext.envelope().clone(), received)
        .unwrap();
    assert!(page.ciphertext.is_registered());
    let dirty = f
        .admission
        .reserve(Some(&cache), ResourceClass::DirtyCiphertext, length)
        .unwrap();
    f.admission.stop();
    f.store.writer.enqueue(page, dirty).unwrap();
    drive(&f.reactor, f.store.writer.drain(&scope(&env))).unwrap();
    assert!(f.store.writer.index().lookup(&id).unwrap().is_some());
    assert!(f.store.writer.is_idle());
}

#[test]
fn registered_persistence_reclaims_cached_pages_through_callback() {
    use crate::rdma::links::tests::{link_up, receive_registered, world};
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().unwrap();
    let mut page = f.copy(1, 64);
    let id = page.ciphertext.envelope().page.clone();
    let cache = page.metadata.version.object.cache.clone();
    let mut w = world();
    let env = w.env.clone();
    link_up(&env, &mut w);
    let received = receive_registered(&env, &mut w, &page.ciphertext);
    let length = received.len();
    let reservation = f
        .admission
        .reserve(Some(&cache), ResourceClass::Ciphertext, length)
        .unwrap();
    page.ciphertext = crate::memory::BufferPool::new(f.admission.clone())
        .registered_ciphertext(reservation, page.ciphertext.envelope().clone(), received)
        .unwrap();
    let dirty = f
        .admission
        .reserve(Some(&cache), ResourceClass::DirtyCiphertext, length)
        .unwrap();
    // Stand-in for reclaimable cached pages: fill the remaining Ciphertext
    // quota so only the caller's reclamation can make room.
    let cached = std::cell::RefCell::new(Vec::new());
    let mut chunk = f.admission.limit(ResourceClass::Ciphertext);
    while chunk > 0 {
        match f
            .admission
            .reserve(Some(&cache), ResourceClass::Ciphertext, chunk)
        {
            Ok(charge) => cached.borrow_mut().push(charge),
            Err(_) => chunk /= 2,
        }
    }
    let calls = std::cell::Cell::new(0);
    f.admission.stop();
    let ticket = f
        .store
        .writer
        .enqueue_reclaiming(page, dirty, |amount| {
            calls.set(calls.get() + 1);
            let reserve = || {
                f.admission
                    .reserve_completion(Some(&cache), ResourceClass::Ciphertext, amount)
                    .map_err(Error::from)
            };
            match reserve() {
                Err(Error::Overloaded) => {
                    cached.borrow_mut().clear();
                    reserve()
                }
                result => result,
            }
        })
        .unwrap();
    assert_ne!(ticket, 0);
    // Both the registered copy-out and disk staging use the callback.
    assert_eq!(calls.get(), 2);
    assert!(cached.borrow().is_empty());
    drive(&f.reactor, f.store.writer.drain(&scope(&env))).unwrap();
    assert!(f.store.writer.index().lookup(&id).unwrap().is_some());
    assert!(f.store.writer.is_idle());
}

/// A registered page copied out for the disk queue lands in storage aligned
/// for this device, so its staging covers only the header block and persist
/// writes the body in place.
#[test]
fn registered_page_copied_out_for_disk_is_device_aligned() {
    use crate::rdma::links::tests::{link_up, receive_registered, world};
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().unwrap();
    let mut page = f.copy(1, 64);
    let id = page.ciphertext.envelope().page.clone();
    let cache = page.metadata.version.object.cache.clone();
    let mut w = world();
    let env = w.env.clone();
    link_up(&env, &mut w);
    let received = receive_registered(&env, &mut w, &page.ciphertext);
    let length = received.len();
    let reservation = f
        .admission
        .reserve(Some(&cache), ResourceClass::Ciphertext, length)
        .unwrap();
    page.ciphertext = crate::memory::BufferPool::new(f.admission.clone())
        .registered_ciphertext(reservation, page.ciphertext.envelope().clone(), received)
        .unwrap();
    let dirty = f
        .admission
        .reserve(Some(&cache), ResourceClass::DirtyCiphertext, length)
        .unwrap();
    let alignment = f.store.writer.slabs.alignment().unwrap();
    let reserved = std::cell::RefCell::new(Vec::new());
    f.store
        .writer
        .enqueue_reclaiming(page, dirty, |amount| {
            reserved.borrow_mut().push(amount);
            f.admission
                .reserve_completion(Some(&cache), ResourceClass::Ciphertext, amount)
                .map_err(Error::from)
        })
        .unwrap();
    let queued = f.store.writer.copy_only(&id).unwrap().unwrap();
    assert!(!queued.ciphertext.is_registered());
    assert!(queued.ciphertext.is_disk_aligned(alignment));
    let reserved = reserved.borrow();
    assert_eq!(reserved.len(), 2);
    assert!(reserved[0] >= length && reserved[0].is_multiple_of(alignment.length()));
    // Zero-copy staging: only the header block.
    assert_eq!(reserved[1], staging_bytes(&queued, alignment).unwrap());
    assert!(zero_copy_body(&queued, alignment).unwrap().is_some());
    drive(&f.reactor, f.store.writer.drain(&scope(&env))).unwrap();
    assert!(f.store.writer.index().lookup(&id).unwrap().is_some());
}

#[test]
fn registered_page_cached_then_persisted_is_copied_out_once() {
    use crate::rdma::links::tests::{link_up, receive_registered, world};
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().unwrap();
    let mut page = f.copy(1, 64);
    let id = page.ciphertext.envelope().page.clone();
    let cache = page.metadata.version.object.cache.clone();
    let mut w = world();
    let env = w.env.clone();
    link_up(&env, &mut w);
    let received = receive_registered(&env, &mut w, &page.ciphertext);
    let length = received.len();
    let reservation = f
        .admission
        .reserve(Some(&cache), ResourceClass::Ciphertext, length)
        .unwrap();
    let pool = crate::memory::BufferPool::new(f.admission.clone());
    page.ciphertext = pool
        .registered_ciphertext(reservation, page.ciphertext.envelope().clone(), received)
        .unwrap();
    let copies = crate::memory::registered_copy_outs;
    let before = copies();
    // The memory cache retains first, as `publish` runs before `persist_verified`.
    let cached = pool.retainable(page.ciphertext.clone()).unwrap();
    assert!(!cached.is_registered());
    assert_eq!(copies(), before + 1);
    // A second retaining path for the same page shares that copy.
    let again = pool.retainable(page.ciphertext.clone()).unwrap();
    assert!(std::sync::Arc::ptr_eq(&again.inner, &cached.inner));
    let dirty = f
        .admission
        .reserve(Some(&cache), ResourceClass::DirtyCiphertext, length)
        .unwrap();
    let calls = std::cell::Cell::new(0);
    f.store
        .writer
        .enqueue_reclaiming(page, dirty, |amount| {
            calls.set(calls.get() + 1);
            f.admission
                .reserve_completion(Some(&cache), ResourceClass::Ciphertext, amount)
                .map_err(Error::from)
        })
        .unwrap();
    assert_eq!(calls.get(), 1, "disk staging only, no second copy-out");
    assert_eq!(
        copies(),
        before + 1,
        "one copy-out for cache and disk queue"
    );
    drive(&f.reactor, f.store.writer.drain(&scope(&env))).unwrap();
    assert!(f.store.writer.index().lookup(&id).unwrap().is_some());
    drop((cached, again));
    crate::rdma::links::tests::pump(&mut w.a.owner, &mut w.b.owner);
    assert_eq!(
        w.a.links.buffers(
            racer_wire::control::RailId(7),
            rdma_verbs::BufferState::Free
        ),
        Some(2)
    );
}

mod records {
    use super::*;
    use crate::admission::ResourceClass;
    use crate::memory::CiphertextBytes;
    use crate::memory::CiphertextPage;
    use crate::model::ExpiresAt;
    use crate::model::PAGE_BYTES;
    use std::sync::Arc;
    use std::time::UNIX_EPOCH;

    fn admission() -> flow_control::Quotas<AdmissionPolicy> {
        flow_control::Quotas::new(AdmissionPolicy::new(
            crate::test_support::cluster::config(false).limits,
        ))
    }

    fn page(
        admission: &flow_control::Quotas<AdmissionPolicy>,
        length: usize,
        number: u64,
        cache: &str,
        etag: &str,
    ) -> CiphertextCopy {
        let metadata = VersionMetadata {
            content_type: None,
            version: ObjectVersion {
                object: ObjectId {
                    cache: CacheId(cache.into()),
                    key: CacheKey([3; 32]),
                },
                etag: StrongEtag::test_value(etag),
            },
            length: number * PAGE_BYTES + length as u64,
        };
        CiphertextCopy {
            ciphertext: CiphertextPage {
                pinned: true,
                provenance: None,
                inner: Arc::new(CiphertextBytes {
                    pins: Default::default(),
                    envelope: PageEnvelope {
                        page_size: racer_wire::object::PageSize::DEFAULT,
                        cipher: crate::model::PageCipher::Xaes256Gcm,
                        page: PageId {
                            version: metadata.version.clone(),
                            number: PageNumber(number),
                        },
                        key_id: KeyId([1; 16]),
                        nonce: Nonce([2; 24]),
                        plaintext_length: length as u32,
                        ciphertext_length: length as u32 + 16,
                    },
                    storage: crate::memory::fixture_ciphertext_storage(
                        admission,
                        None,
                        &vec![2; length + 16],
                    ),
                }),
            },
            metadata: metadata.for_pin(),
        }
    }

    fn buffer(
        admission: &flow_control::Quotas<AdmissionPolicy>,
        alignment: Alignment,
        length: usize,
    ) -> AlignedBuffer<flow_control::Charge<AdmissionPolicy>> {
        alignment
            .allocate(
                length,
                admission
                    .reserve(None, ResourceClass::Ciphertext, length)
                    .unwrap(),
            )
            .unwrap()
    }

    fn unhex(hex: &str) -> Vec<u8> {
        hex.as_bytes()
            .chunks_exact(2)
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect()
    }

    // Little-endian v5 record header for `page(3, 0, "cache", "v1")` at
    // generation 7, including the header digest. The header is zero padded to
    // 512 bytes, the ciphertext follows at offset 512, and bytes past the
    // ciphertext are zero padding.
    const GOLDEN_HEADER: &str = concat!(
        "5243525041474531050000000002000007000000000000000300000000000000",
        "0000000000000000030000001300000001010101010101010101010101010101",
        "0202020202020202020202020202020202020202020202020303030303030303",
        "0303030303030303030303030303030303030303030303030500000004000000",
        "6361636865227631220000000001000000000000015ee411e2bc3d065d34e43a",
        "0c64935a2cd3e4e7c727f5a86a0aebaa8527b4aec2",
    );
    const GOLDEN_CIPHERTEXT: &str = "02020202020202020202020202020202020202";

    #[test]
    fn current_wire_bytes_and_reused_padding_across_page_and_alignment_boundaries() {
        let admission = admission();
        // Normal header is 177 bytes, plus a 16-byte tag. Straddle both units.
        for (length, number, maximum, geometry, offset) in [
            (1, 0, false, (512, 512, 512), 0),
            (318, 0, false, (512, 512, 512), 512),
            (319, 0, false, (512, 512, 512), 1024),
            (320, 0, false, (512, 512, 512), 512),
            (322, 0, false, (512, 512, 512), 512),
            (323, 0, false, (512, 512, 512), 1024),
            (324, 0, false, (512, 512, 512), 512),
            (3902, 0, false, (4096, 4096, 4096), 4096),
            (3903, 0, false, (4096, 4096, 4096), 8192),
            (3904, 0, false, (4096, 4096, 4096), 4096),
            (3906, 0, false, (4096, 4096, 4096), 4096),
            (3907, 0, false, (4096, 4096, 4096), 8192),
            (3908, 0, false, (4096, 4096, 4096), 4096),
            (PAGE_BYTES as usize, 0, false, (4096, 512, 4096), 512),
            (PAGE_BYTES as usize, 1, true, (512, 4096, 512), 4096),
            (3, 2, true, (4096, 512, 4096), 1536),
        ] {
            // UTF-8 cache IDs are bounded in bytes; strong ETags are ASCII-only.
            let cache = if maximum {
                "é".repeat(MAX_ID_BYTES / 2)
            } else {
                "cache".into()
            };
            let etag = if maximum {
                "x".repeat(MAX_ETAG_BYTES - 2)
            } else {
                "v1".into()
            };
            let mut page = page(&admission, length, number, &cache, &etag);
            let alignment = Alignment::new(geometry.0, geometry.1, geometry.2).unwrap();
            let logical = logical_length(&page).unwrap();
            assert_eq!(
                logical,
                128 + 12 + cache.len() + etag.len() + 2 + 32 + length + 16
            );
            let record = record_length(&page, alignment).unwrap();
            let extent = alignment.extent(offset, record).unwrap();
            assert_eq!(extent.length(), record);
            let block = header_block_len(&page, alignment).unwrap();
            assert_eq!(block % alignment.length(), 0);
            assert_eq!(block + body_len(&page, alignment).unwrap(), record);
            let mut staging = buffer(&admission, alignment, extent.length());
            staging.bytes_mut().unwrap().fill(0xa5);
            let mut encoded =
                encode_at(&page, Generation(u64::MAX), alignment, offset, staging).unwrap();
            assert_eq!(
                parse(&encoded.buffer, encoded.header.extent)
                    .unwrap()
                    .header
                    .envelope,
                *page.ciphertext.envelope()
            );
            assert_eq!(encoded.header.extent, extent);
            assert_eq!(
                decode(&encoded.buffer, &encoded.header).unwrap(),
                *page.ciphertext.envelope()
            );

            // Reuse an actual record, shortening ciphertext into the old payload
            // when possible. This catches stale bytes at the new padding boundary.
            let inner = Arc::get_mut(&mut page.ciphertext.inner).unwrap();
            if length > 1 {
                inner.envelope.plaintext_length -= 1;
                inner.envelope.ciphertext_length -= 1;
                inner.fixture_pop();
                page.metadata.length -= 1;
            }
            inner.fixture_bytes_mut().fill(0x6b);
            // At a rounding boundary, use a same-length replacement instead.
            if record_length(&page, alignment).unwrap() != record {
                let inner = Arc::get_mut(&mut page.ciphertext.inner).unwrap();
                inner.fixture_push(0x6b);
                inner.envelope.plaintext_length += 1;
                inner.envelope.ciphertext_length += 1;
                page.metadata.length += 1;
            }
            encoded = encode_at(&page, Generation(9), alignment, offset, encoded.buffer).unwrap();
            let bytes = encoded.buffer.bytes().unwrap();
            let decoded = parse(&encoded.buffer, extent).unwrap();
            assert_eq!(&bytes[decoded.ciphertext.clone()], page.ciphertext.bytes());
            assert!(bytes[decoded.ciphertext.end..].iter().all(|&b| b == 0));
            assert_eq!(decoded.header.generation, Generation(9));
            assert_eq!(decoded.header.metadata, page.metadata.immutable());
        }
        assert_eq!(admission.used(ResourceClass::Ciphertext), 0);
    }

    #[test]
    fn malformed_inputs_reject_record_errors_before_geometry_checks() {
        let admission = admission();
        let alignment = Alignment::new(512, 512, 512).unwrap();
        let mutations: &[fn(&mut CiphertextCopy)] = &[
            |p| p.metadata.length = 0,
            |p| p.metadata.length = 4,
            |p| p.metadata.length = crate::model::MAX_WIRE_INTEGER + 1,
            |p| p.metadata.version.object.key = CacheKey([4; 32]),
            |p| {
                Arc::get_mut(&mut p.ciphertext.inner)
                    .unwrap()
                    .envelope
                    .page
                    .number = PageNumber(u64::MAX)
            },
            |p| {
                Arc::get_mut(&mut p.ciphertext.inner)
                    .unwrap()
                    .envelope
                    .page
                    .number = PageNumber(1)
            },
            |p| {
                Arc::get_mut(&mut p.ciphertext.inner)
                    .unwrap()
                    .envelope
                    .plaintext_length = 0
            },
            |p| {
                Arc::get_mut(&mut p.ciphertext.inner)
                    .unwrap()
                    .envelope
                    .plaintext_length = PAGE_BYTES as u32 + 1
            },
            |p| {
                Arc::get_mut(&mut p.ciphertext.inner)
                    .unwrap()
                    .envelope
                    .plaintext_length = u32::MAX
            },
            |p| {
                Arc::get_mut(&mut p.ciphertext.inner)
                    .unwrap()
                    .envelope
                    .ciphertext_length = 18
            },
            |p| {
                Arc::get_mut(&mut p.ciphertext.inner).unwrap().fixture_pop();
            },
            |p| {
                Arc::get_mut(&mut p.ciphertext.inner)
                    .unwrap()
                    .fixture_push(0)
            },
            |p| {
                p.metadata.version.object.cache.0.clear();
                Arc::get_mut(&mut p.ciphertext.inner)
                    .unwrap()
                    .envelope
                    .page
                    .version = p.metadata.version.clone();
            },
            |p| {
                p.metadata.version.object.cache.0 = "é".repeat(MAX_ID_BYTES / 2 + 1);
                Arc::get_mut(&mut p.ciphertext.inner)
                    .unwrap()
                    .envelope
                    .page
                    .version = p.metadata.version.clone();
            },
        ];
        for mutate in mutations {
            let mut page = page(&admission, 3, 0, "cache", "v1");
            mutate(&mut page);
            assert_eq!(logical_length(&page), Err(Error::CorruptRecord));
            let baseline = admission.used(ResourceClass::Ciphertext);
            for generation in [Generation(0), Generation(1)] {
                // Bad offset/size must not mask the record error.
                let actual = encode_at(
                    &page,
                    generation,
                    alignment,
                    1,
                    buffer(&admission, alignment, 8192),
                )
                .err();
                assert_eq!(actual, Some(Error::CorruptRecord));
                assert_eq!(admission.used(ResourceClass::Ciphertext), baseline);
            }
        }
    }

    #[test]
    fn sizing_uses_generation_one_and_ignores_historical_freshness() {
        let admission = admission();
        let mut page = page(&admission, 3, 0, "cache", "v1");
        let alignment = Alignment::new(512, 512, 512).unwrap();
        for expiry in [
            UNIX_EPOCH,
            UNIX_EPOCH + std::time::Duration::from_secs(1),
            UNIX_EPOCH + std::time::Duration::from_millis(1),
        ] {
            page.metadata.expires_at = ExpiresAt::from_system_time(expiry).unwrap();
            assert_eq!(logical_length(&page), Ok(200));
            let encoded = encode(
                &page,
                Generation(7),
                alignment,
                buffer(&admission, alignment, 8192),
            )
            .unwrap();
            assert_eq!(
                parse(&encoded.buffer, encoded.header.extent)
                    .unwrap()
                    .header
                    .metadata,
                page.metadata.immutable()
            );
            assert_eq!(
                encode_at(
                    &page,
                    Generation(0),
                    alignment,
                    1,
                    buffer(&admission, alignment, 8192)
                )
                .err(),
                Some(Error::CorruptRecord)
            );
        }
    }

    #[test]
    fn geometry_failures_release_owned_and_retained_charges() {
        let admission = admission();
        let page = page(&admission, 3, 0, "cache", "v1");
        let baseline = admission.used(ResourceClass::Ciphertext);
        let normal = Alignment::new(512, 512, 512).unwrap();
        for (alignment, offset, length, expected) in [
            (normal, 1, 1024, Error::InvalidConfiguration),
            (normal, 0, 1536, Error::InvalidConfiguration),
            (normal, u64::MAX - 1023, 1024, Error::CorruptRecord),
            (
                Alignment::new(512, 512, usize::MAX).unwrap(),
                0,
                512,
                Error::InvalidConfiguration,
            ),
            (
                Alignment::new(512, 1, usize::MAX).unwrap(),
                0,
                512,
                Error::InvalidConfiguration,
            ),
        ] {
            let mut staging = buffer(&admission, normal, length);
            staging.bytes_mut().unwrap().fill(0xa5);
            staging.retain(std::rc::Rc::new(
                admission
                    .reserve(None, ResourceClass::Ciphertext, 17)
                    .unwrap(),
            ));
            assert_eq!(
                encode_at(&page, Generation(1), alignment, offset, staging).err(),
                Some(expected)
            );
            assert_eq!(admission.used(ResourceClass::Ciphertext), baseline);
        }
    }

    /// CPU/memory microbenchmark only: no slabs, files, reactor, or storage I/O.
    /// Run with cargo test --release --lib memory_only_codec_benchmark -- --ignored --nocapture.
    #[test]
    #[ignore = "bounded release-only memory benchmark"]
    fn memory_only_codec_benchmark() {
        use std::hint::black_box;
        use std::time::Instant;
        // This ignored benchmark must fail at runtime, not prevent debug builds.
        #[allow(clippy::assertions_on_constants)]
        {
            assert!(!cfg!(debug_assertions), "run with --release");
        }
        let admission = admission();
        let alignment = Alignment::new(4096, 4096, 4096).unwrap();
        println!(
            "memory-only; 5 samples; median [min,max] ns/record; GiB/s uses logical record bytes (sizing does not touch payload)"
        );
        for (size, length) in [("tiny", 3), ("full", PAGE_BYTES as usize)] {
            for (ids, cache, etag) in [
                ("normal", "cache".into(), "v1".into()),
                (
                    "max",
                    "c".repeat(MAX_ID_BYTES),
                    "x".repeat(MAX_ETAG_BYTES - 2),
                ),
            ] {
                let page = page(&admission, length, 0, &cache, &etag);
                let logical = logical_length(&page).unwrap();
                let extent = alignment.extent(4096, logical).unwrap();
                let mut staging = Some(buffer(&admission, alignment, extent.length()));
                staging.as_mut().unwrap().bytes_mut().unwrap().fill(0xa5);
                for mode in ["sizing", "encode-reuse", "two-sizing+encode"] {
                    let iterations = if mode == "sizing" || size == "tiny" {
                        2000
                    } else {
                        32
                    };
                    let mut run = |count: usize| {
                        let start = Instant::now();
                        for _ in 0..count {
                            let page = black_box(&page);
                            let sizing_count = match mode {
                                "sizing" => 1,
                                "two-sizing+encode" => 2,
                                _ => 0,
                            };
                            for _ in 0..sizing_count {
                                black_box(logical_length(black_box(page)).unwrap());
                            }
                            if mode != "sizing" {
                                let buffer = black_box(staging.take().unwrap());
                                let encoded = encode_at(
                                    page,
                                    black_box(Generation(7)),
                                    black_box(alignment),
                                    black_box(4096),
                                    buffer,
                                )
                                .unwrap();
                                black_box(encoded.buffer.bytes().unwrap());
                                black_box(&encoded.header);
                                staging = Some(encoded.buffer);
                            }
                        }
                        start.elapsed().as_nanos() as f64 / count as f64
                    };
                    run(iterations / 4);
                    let mut values: Vec<_> = (0..5).map(|_| run(iterations)).collect();
                    values.sort_by(f64::total_cmp);
                    let ns = values[2];
                    let gib = logical as f64 / (1u64 << 30) as f64 / (ns / 1e9);
                    println!(
                        "{size}/{ids} {mode} n={iterations}: {ns:.1} [{:.1},{:.1}] ns/record, {gib:.3} logical GiB/s",
                        values[0], values[4]
                    );
                }
            }
        }
    }

    #[test]
    fn current_record_matches_golden_vector() {
        let admission = admission();
        let page = page(&admission, 3, 0, "cache", "v1");
        let alignment = Alignment::new(512, 512, 512).unwrap();
        let encoded = crate::store::encode_unit_aligned_at(
            &page,
            Generation(7),
            alignment,
            0,
            buffer(&admission, alignment, 1024),
        )
        .unwrap();
        let bytes = encoded.buffer.bytes().unwrap();
        let header = unhex(GOLDEN_HEADER);
        let ciphertext = unhex(GOLDEN_CIPHERTEXT);
        assert_eq!(bytes[..header.len()], header);
        assert!(bytes[header.len()..512].iter().all(|&b| b == 0));
        assert_eq!(bytes[512..512 + ciphertext.len()], ciphertext);
        assert!(bytes[512 + ciphertext.len()..].iter().all(|&b| b == 0));
        let parsed = parse_bytes(bytes, Extent::new(0, 1024).unwrap()).unwrap();
        assert_eq!(parsed.header.format_version, FORMAT_VERSION);
    }

    #[test]
    fn current_records_preserve_bounded_content_type_and_reject_malformed_values() {
        let admission = admission();
        let mut page = page(&admission, 3, 0, "cache", "v1");
        page.metadata.content_type = Some(crate::model::ContentType::parse(b"text/plain").unwrap());
        let alignment = Alignment::new(512, 512, 512).unwrap();
        let encoded = encode(
            &page,
            Generation(7),
            alignment,
            buffer(&admission, alignment, 8192),
        )
        .unwrap();
        let parsed = parse(&encoded.buffer, encoded.header.extent).unwrap();
        assert_eq!(parsed.header.format_version, FORMAT_VERSION);
        assert_eq!(parsed.header.metadata, page.metadata.immutable());

        let mut corrupted = encoded.buffer.bytes().unwrap().to_vec();
        let start = corrupted
            .windows(10)
            .position(|w| w == b"text/plain")
            .unwrap();
        corrupted[start] = b'\r';
        let end = real_header_end(&corrupted);
        let digest = Sha256::digest(&corrupted[..end - 32]);
        corrupted[end - 32..end].copy_from_slice(&digest);
        assert!(parse_bytes(&corrupted, encoded.header.extent).is_err());
    }

    #[test]
    fn only_current_version_is_accepted_even_with_valid_header_digest() {
        let admission = admission();
        let page = page(&admission, 3, 0, "cache", "v1");
        let alignment = Alignment::new(512, 512, 512).unwrap();
        let encoded = encode(
            &page,
            Generation(7),
            alignment,
            buffer(&admission, alignment, 8192),
        )
        .unwrap();
        let original = encoded.buffer.bytes().unwrap();
        assert_eq!(&original[8..12], &FORMAT_VERSION.to_le_bytes());
        let header_len = real_header_end(original);
        // The content type length follows the cache and ETag bytes.
        let field_offset = 128 + "cache".len() + "\"v1\"".len();
        assert_eq!(&original[field_offset..field_offset + 4], &[0; 4]);
        for version in [0, FORMAT_VERSION, FORMAT_VERSION + 1, u32::MAX] {
            let mut bytes = original.to_vec();
            bytes[8..12].copy_from_slice(&version.to_le_bytes());
            let digest = Sha256::digest(&bytes[..header_len - 32]);
            bytes[header_len - 32..header_len].copy_from_slice(&digest);
            let parsed = parse_bytes(&bytes, encoded.header.extent);
            if version == FORMAT_VERSION {
                assert_eq!(parsed.unwrap().header.envelope, *page.ciphertext.envelope());
            } else {
                assert!(
                    matches!(parsed, Err(Error::CorruptRecord)),
                    "version {version}"
                );
            }
        }

        // A current-version header cannot omit a mandatory field even if
        // the framing hash and lengths have been recomputed by the producer.
        let mut missing_field = original.to_vec();
        missing_field.drain(field_offset..field_offset + 4);
        missing_field.splice(header_len - 4..header_len - 4, [0; 4]);
        let shorter_header = header_len - 4;
        let digest = Sha256::digest(&missing_field[..shorter_header - 32]);
        missing_field[shorter_header - 32..shorter_header].copy_from_slice(&digest);
        assert!(matches!(
            parse_bytes(&missing_field, encoded.header.extent),
            Err(Error::CorruptRecord)
        ));

        let mut damaged_field = original.to_vec();
        damaged_field[field_offset] ^= 1;
        assert!(matches!(
            parse_bytes(&damaged_field, encoded.header.extent),
            Err(Error::CorruptRecord)
        ));
    }

    /// Encode `page(3, 0, "cache", etag)` with a 512-byte record unit, the
    /// densest layout readers accept.
    fn encoded_current(
        admission: &flow_control::Quotas<AdmissionPolicy>,
        etag: &str,
    ) -> (Vec<u8>, Extent) {
        let page = page(admission, 3, 0, "cache", etag);
        let alignment = Alignment::new(512, 512, 512).unwrap();
        let encoded = crate::store::encode_unit_aligned_at(
            &page,
            Generation(7),
            alignment,
            0,
            buffer(admission, alignment, 1024),
        )
        .unwrap();
        (
            encoded.buffer.bytes().unwrap().to_vec(),
            encoded.header.extent,
        )
    }

    #[test]
    fn ciphertext_starts_at_aligned_header_block_across_boundaries() {
        let admission = admission();
        // The real header is 179 bytes plus the ETag length for "cache" IDs.
        for unit in [512, 4096] {
            let alignment = Alignment::new(unit, unit as u64, unit).unwrap();
            for real in [512 - 1, 512, 512 + 1, 4096 - 1, 4096, 4096 + 1] {
                let etag = "x".repeat(real - 179);
                for content_type in [None, Some("text/plain")] {
                    let mut page = page(&admission, 3, 0, "cache", &etag);
                    page.metadata.content_type = content_type
                        .map(|v| crate::model::ContentType::parse(v.as_bytes()).unwrap());
                    let extra = content_type.map_or(0, str::len);
                    // The record unit has a 4 KiB floor for direct reads.
                    let record_unit = unit.max(crate::store::CIPHERTEXT_ALIGNMENT);
                    let block = header_block_len(&page, alignment).unwrap();
                    assert_eq!(block, (real + extra).next_multiple_of(record_unit));
                    assert_eq!(body_len(&page, alignment).unwrap(), record_unit);
                    let record = record_length(&page, alignment).unwrap();
                    assert_eq!(record, block + record_unit);
                    let mut staging = buffer(&admission, alignment, record);
                    staging.bytes_mut().unwrap().fill(0xa5);
                    let encoded =
                        encode_at(&page, Generation(3), alignment, unit as u64, staging).unwrap();
                    let bytes = encoded.buffer.bytes().unwrap();
                    assert_eq!(real_header_end(bytes), real + extra);
                    assert_eq!(
                        u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize,
                        block
                    );
                    assert!(bytes[real + extra..block].iter().all(|&b| b == 0));
                    let parsed = parse(&encoded.buffer, encoded.header.extent).unwrap();
                    assert_eq!(parsed.ciphertext, block..block + 19);
                    assert_eq!(&bytes[parsed.ciphertext.clone()], page.ciphertext.bytes());
                    assert!(bytes[block + 19..].iter().all(|&b| b == 0));
                    assert_eq!(parsed.header.metadata, page.metadata.immutable());

                    let mut header = vec![0xa5; block];
                    write_header(&page, Generation(3), alignment, &mut header).unwrap();
                    assert_eq!(header, bytes[..block]);
                    let mut short = vec![0; block - 1];
                    assert_eq!(
                        write_header(&page, Generation(3), alignment, &mut short),
                        Err(Error::InvalidConfiguration)
                    );
                }
            }
        }
    }

    #[test]
    fn current_rejects_nonzero_padding_and_bad_header_lengths() {
        let admission = admission();
        let (original, extent) = encoded_current(&admission, "v1");
        let real = real_header_end(&original);
        assert!(parse_bytes(&original, extent).is_ok());

        for at in [real, 300, 511] {
            let mut bytes = original.clone();
            bytes[at] = 1;
            assert_eq!(
                parse_bytes(&bytes, extent).err(),
                Some(Error::CorruptRecord),
                "padding byte {at}"
            );
        }
        // Misaligned, shorter than the real header, too large, and past the record.
        for header_len in [513u32, 768, 256, real as u32, 0, 1024, 1536] {
            let mut bytes = original.clone();
            bytes[12..16].copy_from_slice(&header_len.to_le_bytes());
            let digest = Sha256::digest(&bytes[..real - 32]);
            bytes[real - 32..real].copy_from_slice(&digest);
            assert_eq!(
                parse_bytes(&bytes, extent).err(),
                Some(Error::CorruptRecord),
                "header_len {header_len}"
            );
        }
        // A header block that leaves no room for the ciphertext.
        let mut bytes = original.clone();
        bytes[12..16].copy_from_slice(&1024u32.to_le_bytes());
        let digest = Sha256::digest(&bytes[..real - 32]);
        bytes[real - 32..real].copy_from_slice(&digest);
        bytes.resize(1536, 0);
        let moved: Vec<u8> = bytes[512..531].to_vec();
        bytes[1024..1043].copy_from_slice(&moved);
        bytes[512..531].fill(0);
        assert!(parse_bytes(&bytes, Extent::new(0, 1536).unwrap()).is_ok());
        assert_eq!(
            parse_bytes(&bytes[..1024], Extent::new(0, 1024).unwrap()).err(),
            Some(Error::CorruptRecord)
        );
    }

    #[test]
    fn v1_layout_record_is_rejected() {
        let admission = admission();
        let (original, extent) = encoded_current(&admission, "v1");
        let real = real_header_end(&original);
        // Rebuild the v1 layout: unpadded header, ciphertext right after it.
        let mut bytes = vec![0; extent.length()];
        bytes[..real].copy_from_slice(&original[..real]);
        bytes[real..real + 19].copy_from_slice(&original[512..531]);
        bytes[8..12].copy_from_slice(&1u32.to_le_bytes());
        bytes[12..16].copy_from_slice(&(real as u32).to_le_bytes());
        let digest = Sha256::digest(&bytes[..real - 32]);
        bytes[real - 32..real].copy_from_slice(&digest);
        assert_eq!(
            parse_bytes(&bytes, extent).err(),
            Some(Error::CorruptRecord)
        );
        // Even claiming the current version, the unpadded header is rejected.
        bytes[8..12].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
        let digest = Sha256::digest(&bytes[..real - 32]);
        bytes[real - 32..real].copy_from_slice(&digest);
        assert_eq!(
            parse_bytes(&bytes, extent).err(),
            Some(Error::CorruptRecord)
        );
    }

    #[test]
    fn prefix_parse_and_direct_range_cover_new_and_unit_aligned_records() {
        let admission = admission();
        for unit in [512, 4096] {
            let alignment = Alignment::new(unit, unit as u64, unit).unwrap();
            let page = page(&admission, 3, 0, "cache", "v1");
            let length = record_length(&page, alignment).unwrap();
            let encoded = encode(
                &page,
                Generation(7),
                alignment,
                buffer(&admission, alignment, length),
            )
            .unwrap();
            let bytes = encoded.buffer.bytes().unwrap();
            let extent = encoded.header.extent;
            let full = parse_bytes(bytes, extent).unwrap();
            let block = header_block_len(&page, alignment).unwrap();
            let prefix = parse_prefix(&bytes[..block], extent).unwrap();
            assert_eq!(prefix.ciphertext, full.ciphertext);
            assert_eq!(prefix.header.metadata, full.header.metadata);
            assert!(parse_prefix(&bytes[..block - 1], extent).is_err());
            let mut long = bytes.to_vec();
            long.push(0);
            assert!(parse_prefix(&long, extent).is_err());
            // The 4 KiB record unit floor makes every new record eligible.
            assert_eq!(full.direct_range(), Some(4096..4096 + 19));
        }
        // Records written with a 512-byte header block still parse, but must
        // be read through host memory.
        let (bytes, extent) = encoded_current(&admission, "v1");
        let old = parse_bytes(&bytes, extent).unwrap();
        assert_eq!(old.ciphertext, 512..512 + 19);
        assert_eq!(old.direct_range(), None);
    }

    #[test]
    fn malformed_frames_are_rejected_without_unbounded_allocations() {
        for len in [1, 16, 512] {
            let bytes = vec![0; len];
            assert!(parse_bytes(&bytes, Extent::new(0, len).unwrap()).is_err());
        }
        let mut bytes = vec![0; 512];
        bytes[..8].copy_from_slice(MAGIC);
        bytes[8..12].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
        bytes[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(parse_bytes(&bytes, Extent::new(0, 512).unwrap()).is_err());
    }
}

mod checkpoint {
    use crate::error::Error;
    use crate::model::CacheKey;
    use crate::model::ObjectId;
    use crate::model::ObjectVersion;
    use crate::model::PageId;
    use crate::model::PageNumber;
    use crate::model::StrongEtag;
    use crate::model::VersionMetadata;
    use crate::model::WorkerId;
    use crate::store::catalog::Index;
    use crate::store::catalog::IndexedPage;
    use crate::store::catalog::RecordLocation;
    use crate::store::checkpoint as checkpoint_format;
    use crate::store::checkpoint::*;
    use crate::store::tests::Directory;
    use futures::executor::block_on;
    use page_alloc::Alignment;
    use page_alloc::Extent;
    use page_alloc::SegmentState;
    use page_alloc::Segments;
    use racer_wire::control::CacheId;
    use sha2::Digest;
    use sha2::Sha256;
    use std::fs;
    use std::path::PathBuf;
    use std::rc::Rc;
    const SEGMENT_BYTES: u64 = 4 * 1024 * 1024;

    #[test]
    fn canceled_async_publication_preserves_existing_slots_without_submission() {
        use crate::admission::AdmissionPolicy;
        use crate::runtime::Reactor;
        use crate::runtime::RequestScope;
        use std::time::Duration;
        use std::time::Instant;
        let env = racer_io::Env::host();
        let directory = Directory::new();
        let (index, segments) = state(&env, 8);
        let checkpoint = Checkpointer::new(directory.0.clone(), index, segments);
        checkpoint.configure_geometry(geometry()).unwrap();
        let reactor = Rc::new(Reactor::new(
            Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
                crate::test_support::cluster::config(false).limits,
            ))),
            &env,
        ));
        let scope = RequestScope::host(
            crate::model::RequestId([202; 16]),
            Instant::now() + Duration::from_secs(10),
        )
        .unwrap();
        for slot in ["checkpoint.0", "checkpoint.1"] {
            fs::write(directory.0.join(slot), b"retained cut").unwrap();
        }
        scope.cancel().unwrap();
        assert_eq!(
            block_on(
                checkpoint
                    .publish_async(
                        crate::store::checkpoint::test_cluster(),
                        vec![shard(&env)],
                        reactor.clone(),
                        scope,
                        3,
                        0,
                        1024 * 1024
                    )
                    .unwrap()
            ),
            Err(Error::Canceled)
        );
        assert_eq!(reactor.in_flight(), 0);
        for slot in ["checkpoint.0", "checkpoint.1"] {
            assert_eq!(fs::read(directory.0.join(slot)).unwrap(), b"retained cut");
        }
    }

    #[test]
    fn abandoned_async_publication_fences_io_and_preserves_existing_slots() {
        use crate::admission::AdmissionPolicy;
        use crate::runtime::Reactor;
        use crate::runtime::RequestScope;
        use std::task::Context;
        use std::task::Poll;
        use std::time::Duration;
        use std::time::Instant;
        let env = racer_io::Env::host();
        let directory = Directory::new();
        let (index, segments) = state(&env, 8);
        let checkpoint = Checkpointer::new(directory.0.clone(), index, segments);
        let reactor = Rc::new(Reactor::new(
            Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
                crate::test_support::cluster::config(false).limits,
            ))),
            &env,
        ));
        reactor.init().unwrap();
        let scope = || {
            RequestScope::host(
                crate::model::RequestId([201; 16]),
                Instant::now() + Duration::from_secs(10),
            )
            .unwrap()
        };
        let drive = |mut operation: crate::error::Operation<'static, ()>| {
            let end = Instant::now() + Duration::from_secs(10);
            loop {
                reactor.poll_budgeted(16).unwrap();
                if let Poll::Ready(result) = operation
                    .as_mut()
                    .poll(&mut Context::from_waker(futures::task::noop_waker_ref()))
                {
                    break result;
                }
                assert!(Instant::now() < end);
                reactor.wait(Duration::from_millis(1)).unwrap();
            }
        };
        for slot in ["checkpoint.0", "checkpoint.1"] {
            fs::write(directory.0.join(slot), b"recoverable cut").unwrap();
        }
        let mut abandoned = checkpoint
            .publish_async(
                crate::store::checkpoint::test_cluster(),
                vec![shard(&env)],
                reactor.clone(),
                scope(),
                3,
                0,
                1024 * 1024,
            )
            .unwrap();
        // Encoding runs on a helper thread before the first file submission.
        // Stop at the submission without reaping its completion, so
        // abandonment exercises the actual fence.
        let end = Instant::now() + Duration::from_secs(10);
        while Instant::now() < end {
            assert!(
                abandoned
                    .as_mut()
                    .poll(&mut Context::from_waker(futures::task::noop_waker_ref()))
                    .is_pending()
            );
            if reactor.in_flight() > 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(reactor.in_flight() > 0);
        drop(abandoned);
        // The publication runs on the kernel reactor as one composite
        // operation; its abandoned submissions stay owned until reaped.
        let fence_reactor = reactor.clone();
        drive(Box::pin(std::future::poll_fn(move |_| {
            if fence_reactor.in_flight() == 0 {
                Poll::Ready(Ok(()))
            } else {
                Poll::Pending
            }
        })))
        .unwrap();
        assert_eq!(reactor.in_flight(), 0);
        for slot in ["checkpoint.0", "checkpoint.1"] {
            assert_eq!(
                fs::read(directory.0.join(slot)).unwrap(),
                b"recoverable cut"
            );
        }
    }
    fn geometry() -> CheckpointGeometry {
        CheckpointGeometry::new(
            SEGMENT_BYTES * 2,
            SEGMENT_BYTES,
            2,
            Alignment::new(4096, 4096, 4096).unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn checkpoint_geometry_keeps_item_limit_alignment_errors_and_live_dimensions() {
        let env = racer_io::Env::host();
        let valid = geometry();
        let excessive = CheckpointGeometry {
            slab_bytes: SEGMENT_BYTES * 1_000_001,
            segment_count: 1_000_001,
            ..valid
        };
        assert_eq!(excessive.validate(), Err(Error::CorruptRecord));
        assert_eq!(
            CheckpointGeometry {
                memory_alignment: 3,
                ..excessive
            }
            .validate(),
            Err(Error::CorruptRecord)
        );
        for invalid in [
            CheckpointGeometry {
                slab_bytes: 0,
                ..valid
            },
            CheckpointGeometry {
                segment_bytes: 0,
                ..valid
            },
            CheckpointGeometry {
                segment_count: 0,
                ..valid
            },
            CheckpointGeometry {
                segment_count: 3,
                ..valid
            },
            CheckpointGeometry {
                length_alignment: 3,
                ..valid
            },
        ] {
            assert_eq!(invalid.validate(), Err(Error::CorruptRecord));
        }
        let (_, segments) = state(&env, 8);
        assert_eq!(valid.validate_live(&segments), Ok(()));
        assert_eq!(
            CheckpointGeometry {
                segment_count: 1,
                ..valid
            }
            .validate_live(&segments),
            Err(Error::InvalidConfiguration)
        );
        assert_eq!(
            CheckpointGeometry {
                slab_bytes: SEGMENT_BYTES * 3,
                ..valid
            }
            .validate_live(&segments),
            Err(Error::InvalidConfiguration)
        );
    }

    fn descriptor(etag: &str, length: u64) -> VersionMetadata {
        VersionMetadata {
            content_type: None,
            version: ObjectVersion {
                object: ObjectId {
                    cache: CacheId(crate::test_support::security::CACHE.into()),
                    key: CacheKey([7; 32]),
                },
                etag: StrongEtag::parse(format!("\"{etag}\"").as_bytes()).unwrap(),
            },
            length,
        }
    }

    fn state(env: &racer_io::Env, capacity: usize) -> (Rc<Index>, Rc<Segments>) {
        let g = geometry();
        let index = Rc::new(Index::new(
            WorkerId(0),
            capacity,
            crate::test_support::availability(env),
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
        (index, segments)
    }

    fn shard(env: &racer_io::Env) -> ShardImage {
        let (index, segments) = state(env, 8);
        let metadata = descriptor("v1", 17);
        let page = PageId {
            version: metadata.version.clone(),
            number: PageNumber(0),
        };
        let lease = segments.append(4096).unwrap();
        let allocation = segments
            .snapshot()
            .into_iter()
            .find(|segment| matches!(segment.state, SegmentState::Open))
            .unwrap();
        index
            .publish(
                page,
                IndexedPage {
                    page_size: racer_wire::object::PageSize::DEFAULT,
                    location: RecordLocation {
                        segment: allocation.id,
                        generation: allocation.generation,
                        extent: lease.1,
                    },
                    metadata,
                    key_id: crate::model::key_id_from_generation(1, 1).unwrap(),
                },
            )
            .unwrap();
        drop(lease);
        index.publish_version(descriptor("empty", 0)).unwrap();
        ShardImage {
            worker: WorkerId(0),
            geometry: geometry(),
            index: index.snapshot().unwrap(),
            segments: segments.snapshot(),
            holds: vec![],
        }
    }

    fn image(env: &racer_io::Env, sequence: u64) -> CheckpointImage {
        CheckpointImage {
            version: CHECKPOINT_VERSION,
            page_size: racer_wire::object::PageSize::DEFAULT,
            cluster: crate::store::checkpoint::test_cluster(),
            sequence,
            shards: vec![shard(env)],
        }
    }

    fn resign(bytes: &mut [u8]) {
        let end = bytes.len() - DIGEST_BYTES;
        let digest = Sha256::digest(&bytes[..end]);
        bytes[end..].copy_from_slice(&digest);
    }

    #[test]
    fn recovery_budget_accounts_for_decoded_strings_vectors_and_validation_before_decode() {
        let env = racer_io::Env::host();
        let bytes = encode(&image(&env, 1)).unwrap();
        let required = recovery_memory(&bytes, usize::MAX).unwrap();
        assert!(required > bytes.len());
        assert!(matches!(
            decode_with_budget(&bytes, bytes.len()),
            Err(Error::Overloaded)
        ));
        assert!(matches!(
            decode_with_budget(&bytes, required - 1),
            Err(Error::Overloaded)
        ));
        assert_eq!(decode_with_budget(&bytes, required).unwrap().sequence, 1);
        // Even a checksum-valid geometry may not inflate isolated validation tables
        // beyond the encoded segment count.
        let mut malformed = bytes.clone();
        malformed[90..98].copy_from_slice(&1_000_000u64.to_le_bytes());
        resign(&mut malformed);
        assert!(matches!(
            recovery_memory(&malformed, usize::MAX),
            Err(Error::CorruptRecord)
        ));
        for length in 0..104 {
            assert!(decode_with_budget(&bytes[..length], 1).is_err());
        }
    }

    #[test]
    fn recovery_downsize_falls_back_or_starts_cold_without_retaining_two_images() {
        use crate::store::checkpoint::read_candidates_with_budget;
        let env = racer_io::Env::host();
        let directory = Directory::new();
        let older = encode(&image(&env, 1)).unwrap();
        let mut newer = image(&env, 2);
        for n in 0..20 {
            newer.shards[0]
                .index
                .metadata
                .push(descriptor(&format!("extra-{n}"), 0));
        }
        let newer = encode(&newer).unwrap();
        fs::write(directory.0.join("checkpoint.0"), &older).unwrap();
        fs::write(directory.0.join("checkpoint.1"), &newer).unwrap();
        let budget = recovery_memory(&older, usize::MAX).unwrap();
        // Both encoded files fit; only the older decoded image fits.
        assert!(newer.len() < budget);
        assert_eq!(
            read_candidates_with_budget(&env, &directory.0, budget)
                .unwrap()
                .next()
                .unwrap()
                .1
                .sequence,
            1
        );
        for tiny in [0, 1, older.len(), budget - 1] {
            assert!(
                read_candidates_with_budget(&env, &directory.0, tiny)
                    .unwrap()
                    .next()
                    .is_none()
            );
        }
        assert_eq!(
            read_candidates_with_budget(&env, &directory.0, MAX_CHECKPOINT_BYTES)
                .unwrap()
                .next()
                .unwrap()
                .1
                .sequence,
            2
        );
    }

    /// Rebuild a v2 image as the v1 layout: no cluster field, version 1.
    fn legacy_v1(v2: &[u8]) -> Vec<u8> {
        use sha2::Digest;
        let body = &v2[..v2.len() - 32];
        let mut v1 = body[..32].to_vec();
        v1.extend_from_slice(&body[32 + 36..]);
        v1[8..12].copy_from_slice(&1u32.to_le_bytes());
        let length = (v1.len() + 32) as u64;
        v1[24..32].copy_from_slice(&length.to_le_bytes());
        let digest = sha2::Sha256::digest(&v1);
        v1.extend_from_slice(&digest);
        v1
    }

    #[test]
    fn cluster_round_trips_and_binds_the_digest() {
        let env = racer_io::Env::host();
        let original = image(&env, 3);
        let bytes = encode(&original).unwrap();
        assert_eq!(CHECKPOINT_VERSION, 4);
        assert_eq!(&bytes[32..68], original.cluster.0.as_bytes());
        let decoded = decode(&bytes).unwrap();
        assert_eq!(decoded.cluster, original.cluster);
        assert_eq!(encode(&decoded).unwrap(), bytes);
        // Editing the cluster without the digest is corruption.
        let mut edited = bytes.clone();
        edited[32] = b'4';
        assert!(decode(&edited).is_err());
    }

    #[test]
    fn invalid_cluster_is_rejected_on_encode_and_decode() {
        let env = racer_io::Env::host();
        for bad in [
            "",
            "not-a-uuid",
            "11111111-1111-4111-8111-11111111111",
            "11111111-1111-4111-8111-1111111111111",
            "AAAAAAAA-1111-4111-8111-111111111111",
            "11111111x1111-4111-8111-111111111111",
        ] {
            let mut cut = image(&env, 1);
            cut.cluster = racer_wire::control::ClusterId(bad.into());
            assert!(encode(&cut).is_err(), "{bad}");
        }
        // Same-length invalid bytes with a valid digest still fail to decode.
        use sha2::Digest;
        let bytes = encode(&image(&env, 1)).unwrap();
        let mut body = bytes[..bytes.len() - 32].to_vec();
        body[32..68].copy_from_slice(b"AAAAAAAA-1111-4111-8111-111111111111");
        let digest = sha2::Sha256::digest(&body);
        body.extend_from_slice(&digest);
        assert!(decode(&body).is_err());
        body[32] = 0xff;
        let len = body.len();
        let digest = sha2::Sha256::digest(&body[..len - 32]);
        body[len - 32..].copy_from_slice(&digest);
        assert!(decode(&body).is_err());
    }

    #[test]
    fn legacy_v1_checkpoint_is_a_disposable_cold_start() {
        use crate::store::checkpoint::read_candidates_with_budget;
        let env = racer_io::Env::host();
        let directory = Directory::new();
        let v1 = legacy_v1(&encode(&image(&env, 7)).unwrap());
        assert!(decode(&v1).is_err());
        assert!(recovery_memory(&v1, usize::MAX).is_err());
        // Only v1 on disk: no candidate and no error, so recovery starts cold.
        fs::write(directory.0.join("checkpoint.0"), &v1).unwrap();
        assert!(
            read_candidates_with_budget(&env, &directory.0, MAX_CHECKPOINT_BYTES)
                .unwrap()
                .next()
                .is_none()
        );
        // A v2 slot next to a newer v1 slot is still used. The v1 file is left
        // in place and is replaced by the next publication.
        fs::write(
            directory.0.join("checkpoint.1"),
            encode(&image(&env, 2)).unwrap(),
        )
        .unwrap();
        let found: Vec<_> = read_candidates_with_budget(&env, &directory.0, MAX_CHECKPOINT_BYTES)
            .unwrap()
            .map(|(_, image)| image.sequence)
            .collect();
        assert_eq!(found, vec![2]);
        assert!(directory.0.join("checkpoint.0").exists());
    }

    #[test]
    fn unreadable_slot_is_disposable_but_storage_directory_failure_is_fatal() {
        use crate::store::checkpoint::read_candidates_with_budget;
        use std::os::fd::AsRawFd;
        let env = racer_io::Env::host();
        let directory = Directory::new();
        fs::write(
            directory.0.join("checkpoint.1"),
            encode(&image(&env, 1)).unwrap(),
        )
        .unwrap();
        // Opening a Unix socket as a file fails even when tests run as root.
        let dir = fs::File::open(&directory.0).unwrap();
        let _socket = std::os::unix::net::UnixListener::bind(format!(
            "/proc/self/fd/{}/checkpoint.0",
            dir.as_raw_fd()
        ))
        .unwrap();
        assert_eq!(
            read_candidates_with_budget(&env, &directory.0, MAX_CHECKPOINT_BYTES)
                .unwrap()
                .next()
                .unwrap()
                .1
                .sequence,
            1
        );
        assert!(matches!(
            read_candidates_with_budget(
                &env,
                &directory.0.join("checkpoint.1"),
                MAX_CHECKPOINT_BYTES
            ),
            Err(Error::Io)
        ));
    }

    #[test]
    fn binary_round_trip_retains_locations_keys_metadata_and_is_send() {
        let env = racer_io::Env::host();
        fn assert_send<T: Send>() {}
        assert_send::<ShardImage>();
        let encoded = checkpoint_format::encode(&image(&env, 7)).unwrap();
        let decoded = checkpoint_format::decode(&encoded).unwrap();
        assert_eq!(decoded.sequence, 7);
        assert_eq!(&encoded[..8], b"RACERCP\0");
        assert_eq!(&encoded[8..12], &CHECKPOINT_VERSION.to_le_bytes());
        let shard = &decoded.shards[0];
        assert_eq!(shard.geometry, geometry());
        let (_, entry) = &shard.index.entries[0];
        assert_eq!(entry.metadata, descriptor("v1", 17));
        assert_eq!(
            entry.key_id,
            crate::model::key_id_from_generation(1, 1).unwrap()
        );
        assert_eq!(entry.location.extent.length(), 4096);
        assert!(
            shard
                .index
                .metadata
                .iter()
                .any(|metadata| metadata == &descriptor("empty", 0))
        );
        assert_eq!(checkpoint_format::encode(&decoded).unwrap(), encoded);
    }

    #[test]
    fn layout_digest_round_trips_and_rejects_changed_mapping_before_recovery() {
        let env = racer_io::Env::host();
        let mut cut = image(&env, 7);
        cut.shards[0].geometry.layout_digest = [17; 32];
        let encoded = checkpoint_format::encode(&cut).unwrap();
        let mut decoded = checkpoint_format::decode(&encoded).unwrap();
        assert_eq!(decoded.shards[0].geometry.layout_digest, [17; 32]);
        let (index, segments) = state(&env, 8);
        let recovery = Recovery::new(PathBuf::new(), index.clone(), segments.clone());
        recovery.configure_geometry(geometry()).unwrap();
        assert_eq!(
            block_on(recovery.install_shard(Some(decoded.shards.remove(0)))),
            Err(Error::CorruptRecord)
        );
        assert!(index.snapshot().unwrap().entries.is_empty());
        let mut matching = geometry();
        matching.layout_digest = [17; 32];
        recovery.configure_geometry(matching).unwrap();
        let mut decoded = checkpoint_format::decode(&encoded).unwrap();
        block_on(recovery.install_shard(Some(decoded.shards.remove(0)))).unwrap();
        assert_eq!(index.snapshot().unwrap().entries.len(), 1);
    }

    #[test]
    fn current_metadata_checkpoints_round_trip_without_data_loss() {
        let env = racer_io::Env::host();
        let encoded = checkpoint_format::encode(&image(&env, 9)).unwrap();
        let mut recovered = checkpoint_format::decode(&encoded).unwrap();
        assert_eq!(recovered.version, CHECKPOINT_VERSION);
        assert!(
            recovered.shards[0]
                .index
                .metadata
                .iter()
                .all(|m| m.content_type.is_none())
        );
        assert_eq!(checkpoint_format::encode(&recovered).unwrap(), encoded);
        let value = crate::model::ContentType::parse(b"application/vnd.oci.image.manifest.v1+json")
            .unwrap();
        for m in recovered.shards[0].index.metadata.iter_mut() {
            m.content_type = Some(value.clone());
        }
        for (_, entry) in recovered.shards[0].index.entries.iter_mut() {
            entry.metadata.content_type = Some(value.clone());
        }
        let extended = checkpoint_format::encode(&recovered).unwrap();
        let decoded = checkpoint_format::decode(&extended).unwrap();
        assert_eq!(
            decoded.shards[0].index.entries[0].1.metadata.content_type,
            Some(value.clone())
        );
        assert!(
            decoded.shards[0]
                .index
                .metadata
                .iter()
                .all(|m| m.content_type == Some(value.clone()))
        );
        assert_eq!(checkpoint_format::encode(&decoded).unwrap(), extended);
    }

    #[test]
    fn empty_cut_has_stable_current_binary_vector() {
        let env = racer_io::Env::host();
        let (index, segments) = state(&env, 8);
        let image = CheckpointImage {
            version: CHECKPOINT_VERSION,
            page_size: racer_wire::object::PageSize::DEFAULT,
            cluster: crate::store::checkpoint::test_cluster(),
            sequence: 1,
            shards: vec![ShardImage {
                worker: WorkerId(0),
                geometry: geometry(),
                index: index.snapshot().unwrap(),
                segments: segments.snapshot(),
                holds: vec![],
            }],
        };
        let bytes = checkpoint_format::encode(&image).unwrap();
        assert_eq!(bytes.len(), 252);
        let digest: String = bytes[220..]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(
            digest,
            "bbf59ea8dd0c1f31c0790d92da22835a5d1ab13391ea37c16c8a5dbc824376bf"
        );
    }

    #[test]
    fn populated_cut_has_stable_current_binary_vector() {
        let env = racer_io::Env::host();
        let bytes = checkpoint_format::encode(&image(&env, 7)).unwrap();
        // image(7) layout: header 32 + cluster UUID 36 + shard count 4 + worker 2 + geometry 80
        // + segment count 4 + two segments 50 + page count 4 + descriptor 92
        // (36-byte cache, 32-byte key, 4-byte quoted ETag, length 8, three
        // string lengths 12) + page fields 56 (page number, key ID, segment,
        // generation, extent offset and length) + descriptor count 4 + the
        // standalone "empty" descriptor 95 + hold count 4 = 463 body bytes,
        // then the digest.
        assert_eq!(bytes.len(), 495);
        let digest: String = bytes[463..]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(
            digest,
            "23b6ac07a293ccf5f5ea277ec59980d3fc5a82b66a68b0a2190100ec07e51caa"
        );
        let decoded = checkpoint_format::decode(&bytes).unwrap();
        assert_eq!(decoded.shards[0].index.entries.len(), 1);
        assert_eq!(
            decoded.shards[0].index.entries[0].1.metadata,
            descriptor("v1", 17)
        );
        assert_eq!(checkpoint_format::encode(&decoded).unwrap(), bytes);
    }

    #[test]
    fn other_checkpoint_versions_are_rejected_and_recover_as_cold_cache() {
        let env = racer_io::Env::host();
        let directory = Directory::new();
        for version in [0, CHECKPOINT_VERSION + 1, u32::MAX] {
            let mut cut = image(&env, 9);
            cut.version = version;
            assert!(checkpoint_format::encode(&cut).is_err());
            let mut bytes = checkpoint_format::encode(&image(&env, 9)).unwrap();
            bytes[8..12].copy_from_slice(&version.to_le_bytes());
            let end = bytes.len() - 32;
            let digest = Sha256::digest(&bytes[..end]);
            bytes[end..].copy_from_slice(&digest);
            assert!(checkpoint_format::decode(&bytes).is_err());
            assert!(sequence_hint(&bytes).is_err());
            fs::write(directory.0.join("checkpoint.0"), bytes).unwrap();
            let (index, segments) = state(&env, 8);
            let recovery = Recovery::new(directory.0.clone(), index.clone(), segments);
            recovery.configure_geometry(geometry()).unwrap();
            assert!(
                block_on(recovery.load(&env, geometry().alignment().unwrap()))
                    .unwrap()
                    .is_none()
            );
            block_on(recovery.install_shard(None)).unwrap();
            assert!(index.snapshot().unwrap().entries.is_empty());
        }
    }

    #[test]
    fn metadata_order_does_not_affect_encoding_and_cross_shard_conflicts_fail() {
        let env = racer_io::Env::host();
        let mut image = image(&env, 1);
        image.shards[0]
            .index
            .metadata
            .push(descriptor("another", 1));
        let first = checkpoint_format::encode(&image).unwrap();
        image.shards[0].index.metadata.reverse();
        assert_eq!(checkpoint_format::encode(&image).unwrap(), first);
        let mut other = shard(&env);
        other.worker = WorkerId(1);
        other.index.entries.clear();
        other.index.metadata = vec![descriptor("v1", 18)];
        image.shards.push(other);
        assert!(checkpoint_format::encode(&image).is_err());
    }

    #[test]
    fn newer_incompatible_geometry_or_catalog_falls_back_and_keys_filter_on_load() {
        let env = racer_io::Env::host();
        let directory = Directory::new();
        fs::write(
            directory.0.join("checkpoint.0"),
            checkpoint_format::encode(&image(&env, 1)).unwrap(),
        )
        .unwrap();
        let mut newer = image(&env, 2);
        newer.shards[0].geometry.memory_alignment = 8192;
        fs::write(
            directory.0.join("checkpoint.1"),
            checkpoint_format::encode(&newer).unwrap(),
        )
        .unwrap();
        let (index, segments) = state(&env, 1);
        let recovery = Recovery::new(directory.0.clone(), index, segments);
        recovery.configure_geometry(geometry()).unwrap();
        let recovered =
            block_on(recovery.load_filtered(&env, geometry().alignment().unwrap(), |_, _| false))
                .unwrap()
                .unwrap();
        assert_eq!(recovered.sequence, 1);
        assert!(recovered.shards[0].index.entries.is_empty());
        assert_eq!(recovered.shards[0].index.metadata.len(), 1);
        newer.shards[0].geometry = geometry();
        newer.shards[0].index.metadata.push(descriptor("extra", 0));
        fs::write(
            directory.0.join("checkpoint.1"),
            checkpoint_format::encode(&newer).unwrap(),
        )
        .unwrap();
        assert_eq!(
            block_on(recovery.load(&env, geometry().alignment().unwrap()))
                .unwrap()
                .unwrap()
                .sequence,
            1
        );
    }

    #[test]
    fn oversized_sparse_files_and_symlinks_are_rejected_without_payload_reads() {
        use std::os::unix::fs::symlink;
        let env = racer_io::Env::host();
        let directory = Directory::new();
        let file = fs::File::create(directory.0.join("checkpoint.0")).unwrap();
        file.set_len(MAX_CHECKPOINT_BYTES as u64 + 1).unwrap();
        fs::write(
            directory.0.join("payload"),
            checkpoint_format::encode(&image(&env, 3)).unwrap(),
        )
        .unwrap();
        symlink(
            directory.0.join("payload"),
            directory.0.join("checkpoint.1"),
        )
        .unwrap();
        let (index, segments) = state(&env, 8);
        let recovery = Recovery::new(directory.0.clone(), index, segments);
        assert!(
            block_on(recovery.load(&env, geometry().alignment().unwrap()))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn malformed_hash_version_length_counts_and_trailing_bytes_are_rejected() {
        let env = racer_io::Env::host();
        let encoded = checkpoint_format::encode(&image(&env, 1)).unwrap();
        for cut in [0, 7, 31, encoded.len() - 1] {
            assert!(checkpoint_format::decode(&encoded[..cut]).is_err());
        }
        let mut corrupt = encoded.clone();
        corrupt[20] ^= 1;
        assert!(checkpoint_format::decode(&corrupt).is_err());
        for (offset, value) in [(8, 5u32), (12, 1), (32, u32::MAX)] {
            let mut corrupt = encoded.clone();
            corrupt[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
            resign(&mut corrupt);
            assert!(checkpoint_format::decode(&corrupt).is_err());
        }
        let mut corrupt = encoded.clone();
        corrupt[24..32].copy_from_slice(&1u64.to_le_bytes());
        resign(&mut corrupt);
        assert!(checkpoint_format::decode(&corrupt).is_err());
        let mut corrupt = encoded;
        corrupt.push(0);
        assert!(checkpoint_format::decode(&corrupt).is_err());
    }

    #[test]
    fn invalid_generation_bounds_duplicates_and_descriptor_conflicts_are_rejected() {
        let env = racer_io::Env::host();
        let mut bad = image(&env, 1);
        bad.shards[0].index.entries[0].1.location.generation.0 += 1;
        assert!(checkpoint_format::encode(&bad).is_err());
        let mut bad = image(&env, 1);
        bad.shards[0].index.entries[0].1.location.extent =
            Extent::new(SEGMENT_BYTES, 4096).unwrap();
        assert!(checkpoint_format::encode(&bad).is_err());
        let mut bad = image(&env, 1);
        let duplicate = bad.shards[0].index.entries[0].clone();
        bad.shards[0].index.entries.push(duplicate);
        assert!(checkpoint_format::encode(&bad).is_err());
        let mut bad = image(&env, 1);
        bad.shards[0].index.metadata.push(descriptor("v1", 18));
        assert!(checkpoint_format::encode(&bad).is_err());
    }

    #[test]
    fn overlapping_mappings_are_rejected() {
        let env = racer_io::Env::host();
        let mut bad = image(&env, 1);
        let mut overlapping = bad.shards[0].index.entries[0].clone();
        overlapping.0.version.object.key = CacheKey([8; 32]);
        overlapping.1.metadata.version = overlapping.0.version.clone();
        bad.shards[0].index.entries.push(overlapping);
        assert!(checkpoint_format::encode(&bad).is_err());
    }

    #[test]
    fn alternating_publication_falls_back_to_valid_older_cut_and_ignores_temp_and_payload() {
        let env = racer_io::Env::host();
        let directory = Directory::new();
        let (index, segments) = state(&env, 8);
        let checkpointer = Checkpointer::new(directory.0.clone(), index.clone(), segments.clone());
        let recovery = Recovery::new(directory.0.clone(), index, segments);
        recovery.configure_geometry(geometry()).unwrap();
        assert!(
            block_on(recovery.load(&env, geometry().alignment().unwrap()))
                .unwrap()
                .is_none()
        );
        block_on(checkpointer.publish(
            &env,
            crate::store::checkpoint::test_cluster(),
            vec![shard(&env)],
        ))
        .unwrap();
        block_on(checkpointer.publish(
            &env,
            crate::store::checkpoint::test_cluster(),
            vec![shard(&env)],
        ))
        .unwrap();
        let load = || {
            block_on(recovery.load(&env, geometry().alignment().unwrap()))
                .unwrap()
                .unwrap()
        };
        assert_eq!(load().sequence, 2);
        fs::write(directory.0.join("checkpoint.1"), b"torn").unwrap();
        fs::write(
            directory.0.join(".checkpoint.tmp"),
            checkpoint_format::encode(&image(&env, 99)).unwrap(),
        )
        .unwrap();
        fs::write(directory.0.join("slab.0"), b"payload must not be scanned").unwrap();
        assert_eq!(load().sequence, 1);
        block_on(checkpointer.publish(
            &env,
            crate::store::checkpoint::test_cluster(),
            vec![shard(&env)],
        ))
        .unwrap();
        assert_eq!(load().sequence, 2);
        assert_eq!(
            fs::read(directory.0.join("slab.0")).unwrap(),
            b"payload must not be scanned"
        );
        fs::write(directory.0.join("checkpoint.0"), b"bad").unwrap();
        fs::write(directory.0.join("checkpoint.1"), b"bad").unwrap();
        assert!(
            block_on(recovery.load(&env, geometry().alignment().unwrap()))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn recovery_validates_before_mutation_seals_segments_and_filters_missing_keys() {
        let env = racer_io::Env::host();
        let directory = Directory::new();
        let (index, segments) = state(&env, 8);
        let keep = descriptor("keep", 0);
        index
            .publish_current(crate::model::ObjectMetadata {
                content_type: None,
                version: keep.version.clone(),
                length: keep.length,
                expires_at: crate::model::ExpiresAt::test_time(
                    std::time::SystemTime::now() + std::time::Duration::from_secs(300),
                ),
            })
            .unwrap();
        assert!(index.current(&keep.version.object).unwrap().is_some());
        let recovery = Recovery::new(directory.0.clone(), index.clone(), segments.clone());
        recovery.configure_geometry(geometry()).unwrap();
        let before = segments.snapshot();
        let mut bad = shard(&env);
        bad.index.entries[0].1.location.generation.0 += 1;
        assert!(block_on(recovery.install_shard(Some(bad))).is_err());
        assert!(
            index
                .version(&descriptor("keep", 0).version)
                .unwrap()
                .is_some()
        );
        assert_eq!(segments.snapshot()[0].used_bytes, before[0].used_bytes);
        let mut recovered = image(&env, 1);
        let page = recovered.shards[0].index.entries[0].0.clone();
        Recovery::filter_available(&mut recovered, |_| true, |_, _| false);
        block_on(recovery.install_shard(recovered.shards.pop())).unwrap();
        assert!(index.lookup(&page).unwrap().is_none());
        assert!(
            index
                .version(&descriptor("empty", 0).version)
                .unwrap()
                .is_some()
        );
        assert!(
            segments
                .snapshot()
                .iter()
                .all(|segment| !matches!(segment.state, SegmentState::Open))
        );
        assert!(index.current(&page.version.object).unwrap().is_none());
        block_on(recovery.install_shard(Some(shard(&env)))).unwrap();
        assert!(index.lookup(&page).unwrap().is_some());
        block_on(recovery.install_shard(None)).unwrap();
        assert!(index.lookup(&page).unwrap().is_none());
        assert!(
            index
                .version(&descriptor("empty", 0).version)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn catalog_capacity_failure_preserves_all_live_state() {
        let env = racer_io::Env::host();
        let directory = Directory::new();
        let (index, segments) = state(&env, 1);
        index.publish_version(descriptor("keep", 0)).unwrap();
        let recovery = Recovery::new(directory.0.clone(), index.clone(), segments.clone());
        recovery.configure_geometry(geometry()).unwrap();
        let mut recovered = shard(&env);
        recovered.index.metadata = vec![descriptor("one", 0), descriptor("two", 0)];
        assert!(block_on(recovery.install_shard(Some(recovered))).is_err());
        assert!(
            index
                .version(&descriptor("keep", 0).version)
                .unwrap()
                .is_some()
        );
        assert!(
            segments
                .snapshot()
                .iter()
                .all(|segment| segment.used_bytes == 0)
        );
    }

    #[test]
    fn snapshot_freeze_requires_explicit_owner_release() {
        let env = racer_io::Env::host();
        let directory = Directory::new();
        let (index, segments) = state(&env, 8);
        let checkpointer =
            Checkpointer::new(directory.0.join("not-created"), index, segments.clone());
        assert!(!directory.0.join("not-created").exists());
        checkpointer.configure_geometry(geometry()).unwrap();
        let snapshot = block_on(checkpointer.snapshot_shard()).unwrap();
        assert!(segments.append(4096).is_err());
        assert!(block_on(checkpointer.snapshot_shard()).is_err());
        drop(snapshot);
        assert!(segments.append(4096).is_err());
        checkpointer.finish_snapshot();
        checkpointer.finish_snapshot();
        assert!(segments.append(4096).is_ok());
    }

    #[test]
    fn frozen_recovery_rejects_before_mutating_index_and_retries_after_release() {
        let env = racer_io::Env::host();
        let directory = Directory::new();
        let (index, segments) = state(&env, 8);
        index.publish_version(descriptor("keep", 0)).unwrap();
        let recovery = Recovery::new(directory.0.clone(), index.clone(), segments.clone());
        recovery.configure_geometry(geometry()).unwrap();
        let checkpointer = Checkpointer::new(directory.0.clone(), index.clone(), segments.clone());
        checkpointer.configure_geometry(geometry()).unwrap();
        block_on(checkpointer.snapshot_shard()).unwrap();
        assert_eq!(
            block_on(recovery.install_shard(Some(shard(&env)))),
            Err(Error::Overloaded)
        );
        assert!(
            index
                .version(&descriptor("keep", 0).version)
                .unwrap()
                .is_some()
        );
        assert!(
            segments
                .snapshot()
                .iter()
                .all(|segment| segment.used_bytes == 0)
        );
        checkpointer.finish_snapshot();
        block_on(recovery.install_shard(Some(shard(&env)))).unwrap();
        assert!(
            index
                .version(&descriptor("keep", 0).version)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn checkpoint_alignment_errors_are_corruption_and_live_mismatch_is_configuration() {
        let env = racer_io::Env::host();
        for alignment in [0, 3, u64::MAX] {
            let mut bad = geometry();
            bad.memory_alignment = alignment;
            assert_eq!(bad.validate(), Err(Error::CorruptRecord));
        }
        let (index, segments) = state(&env, 8);
        let checkpointer = Checkpointer::new(PathBuf::new(), index, segments);
        let mut mismatch = geometry();
        mismatch.memory_alignment *= 2;
        assert_eq!(
            checkpointer.configure_geometry(mismatch),
            Err(Error::InvalidConfiguration)
        );
    }

    #[test]
    fn dropping_checkpointer_releases_successful_freeze() {
        let env = racer_io::Env::host();
        let (index, segments) = state(&env, 8);
        let checkpointer = Checkpointer::new(PathBuf::new(), index, segments.clone());
        checkpointer.configure_geometry(geometry()).unwrap();
        block_on(checkpointer.snapshot_shard()).unwrap();
        assert!(segments.append(4096).is_err());
        drop(checkpointer);
        assert!(segments.append(4096).is_ok());
    }

    #[test]
    fn dropping_incremental_snapshot_future_releases_in_progress_freeze() {
        let env = racer_io::Env::host();
        let (index, segments) = state(&env, 256);
        let metadata = descriptor("many-pages", 128 * crate::model::PAGE_BYTES);
        for number in 0..128 {
            let (lease, extent) = segments.append(4096).unwrap();
            index
                .publish(
                    PageId {
                        version: metadata.version.clone(),
                        number: PageNumber(number),
                    },
                    IndexedPage {
                        page_size: racer_wire::object::PageSize::DEFAULT,
                        metadata: metadata.clone(),
                        key_id: crate::model::key_id_from_generation(1, 1).unwrap(),
                        location: RecordLocation {
                            segment: lease.id(),
                            generation: lease.generation(),
                            extent,
                        },
                    },
                )
                .unwrap();
        }
        let checkpointer = Rc::new(Checkpointer::new(PathBuf::new(), index, segments.clone()));
        checkpointer.configure_geometry(geometry()).unwrap();
        let mut snapshot = checkpointer.snapshot_incremental(4 * 1024 * 1024);
        assert!(
            snapshot
                .as_mut()
                .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
                .is_pending()
        );
        assert!(segments.append(4096).is_err());
        drop(snapshot);
        assert!(segments.append(4096).is_ok());
    }

    #[test]
    fn failed_snapshot_releases_owner_and_failed_publication_preserves_prior_cut() {
        let env = racer_io::Env::host();
        let directory = Directory::new();
        let (index, segments) = state(&env, 8);
        let checkpointer = Checkpointer::new(directory.0.clone(), index.clone(), segments.clone());
        checkpointer.configure_geometry(geometry()).unwrap();
        let invalid = shard(&env).index.entries.pop().unwrap();
        index.publish(invalid.0, invalid.1).unwrap();
        // The index references a generation without an allocated record in this table.
        assert!(block_on(checkpointer.snapshot_shard()).is_err());
        assert!(segments.append(4096).is_ok());

        block_on(checkpointer.publish(
            &env,
            crate::store::checkpoint::test_cluster(),
            vec![shard(&env)],
        ))
        .unwrap();
        // Force rename to fail while leaving the previously published slot readable.
        fs::create_dir(directory.0.join("checkpoint.1")).unwrap();
        assert!(
            block_on(checkpointer.publish(
                &env,
                crate::store::checkpoint::test_cluster(),
                vec![shard(&env)]
            ))
            .is_err()
        );
        let recovery = Recovery::new(directory.0.clone(), index, segments);
        let recovered = block_on(recovery.load(&env, geometry().alignment().unwrap()))
            .unwrap()
            .unwrap();
        assert_eq!(recovered.sequence, 1);
        assert!(fs::read_dir(&directory.0).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".tmp")
        }));
    }

    #[test]
    fn outstanding_lease_and_wrong_worker_cannot_partially_install() {
        let env = racer_io::Env::host();
        let directory = Directory::new();
        let (index, segments) = state(&env, 8);
        index.publish_version(descriptor("keep", 0)).unwrap();
        let recovery = Recovery::new(directory.0.clone(), index.clone(), segments.clone());
        recovery.configure_geometry(geometry()).unwrap();
        let lease = segments.append(4096).unwrap();
        assert!(block_on(recovery.install_shard(Some(shard(&env)))).is_err());
        assert!(
            index
                .version(&descriptor("keep", 0).version)
                .unwrap()
                .is_some()
        );
        drop(lease);
        let mut wrong = shard(&env);
        wrong.worker = WorkerId(1);
        assert!(block_on(recovery.install_shard(Some(wrong))).is_err());
        assert!(
            index
                .version(&descriptor("keep", 0).version)
                .unwrap()
                .is_some()
        );
    }
}

/// Ciphertext quota charged by enqueueing `page`, which is the staging reservation.
fn enqueue_staging(f: &Fixture, page: CiphertextCopy) -> usize {
    let before = f.admission.used(ResourceClass::Ciphertext);
    f.enqueue(page).unwrap();
    f.admission.used(ResourceClass::Ciphertext) - before
}

#[test]
fn zero_copy_persist_stages_only_header_and_round_trips() {
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().unwrap();
    let alignment = f.store.writer.slabs().alignment().unwrap();
    for length in [23, 4096, crate::model::PAGE_BYTES as usize] {
        let number = (length % 251) as u8 + 1;
        let page = f.aligned_copy(number, length);
        assert!(zero_copy_body(&page, alignment).unwrap().is_some());
        let header = header_block_len(&page, alignment).unwrap();
        assert_eq!(staging_bytes(&page, alignment).unwrap(), header);
        let id = page.ciphertext.envelope().page.clone();
        let before = page.ciphertext.disk_body(alignment).unwrap().to_vec();
        assert_eq!(enqueue_staging(&f, page.clone()), header);
        let request = scope(&env);
        assert_eq!(
            drive(&f.reactor, f.store.writer.progress(1, &request)).unwrap(),
            1
        );
        // The device write borrowed, and did not mutate, the shared page.
        assert_eq!(page.ciphertext.disk_body(alignment).unwrap(), &before[..]);
        let read = drive(&f.reactor, f.store.reader.read(&id, &request))
            .unwrap()
            .unwrap();
        assert_eq!(read.ciphertext.bytes(), page.ciphertext.bytes());
        assert_eq!(read.ciphertext.envelope(), page.ciphertext.envelope());
    }
    assert_eq!(f.metrics.count(crate::telemetry::Event::PersistZeroCopy), 3);
    assert_eq!(
        f.metrics
            .count(crate::telemetry::Event::PersistCopyFallback),
        0
    );
    assert!(f.store.writer.is_idle());
    assert_eq!(f.admission.used(ResourceClass::DirtyCiphertext), 0);
}

#[test]
fn unaligned_page_persists_through_copy_fallback_with_full_staging() {
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().unwrap();
    let alignment = f.store.writer.slabs().alignment().unwrap();
    let page = f.copy(9, 4096);
    assert!(zero_copy_body(&page, alignment).unwrap().is_none());
    let full = staging_capacity(record_length(&page, alignment).unwrap()).unwrap();
    assert_eq!(staging_bytes(&page, alignment).unwrap(), full);
    let id = page.ciphertext.envelope().page.clone();
    assert_eq!(enqueue_staging(&f, page.clone()), full);
    let request = scope(&env);
    assert_eq!(
        drive(&f.reactor, f.store.writer.progress(1, &request)).unwrap(),
        1
    );
    let read = drive(&f.reactor, f.store.reader.read(&id, &request))
        .unwrap()
        .unwrap();
    assert_eq!(read.ciphertext.bytes(), page.ciphertext.bytes());
    assert_eq!(f.metrics.count(crate::telemetry::Event::PersistZeroCopy), 0);
    assert_eq!(
        f.metrics
            .count(crate::telemetry::Event::PersistCopyFallback),
        1
    );
}

#[test]
fn zero_copy_body_serves_a_shorter_record_body_and_rejects_misfits() {
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let page = f.aligned_copy(4, 100);
    let pool = f.pool.alignment();
    let body = page.ciphertext.disk_body(pool).unwrap();
    // A 512-byte device unit takes a unit-aligned prefix of the pool padding.
    let device = Alignment::new(512, 512, 512).unwrap();
    let prefix = disk_body_prefix(&page.ciphertext, device, 512).unwrap();
    assert_eq!(prefix.as_ptr(), body.as_ptr());
    assert_eq!(&prefix[..116], page.ciphertext.bytes());
    assert!(prefix[116..].iter().all(|&b| b == 0));
    // Lengths beyond the padding or off the device unit are refused.
    assert!(disk_body_prefix(&page.ciphertext, device, body.len() + 512).is_none());
    assert!(disk_body_prefix(&page.ciphertext, device, 100).is_none());
    // Owned pages never expose a disk body.
    assert!(disk_body_prefix(&f.copy(4, 100).ciphertext, device, 512).is_none());
}

#[test]
fn zero_copy_write_failure_releases_charges_and_does_not_publish() {
    use racer_io::sim::{Fault, SimOs};
    for fault in [Fault::Errno(libc::EIO), Fault::Short(512)] {
        let simulation = SimOs::new();
        let env = racer_io::Env::sim(&simulation, racer_io::WorkerCtx::host());
        let f = Fixture::new(&env);
        let _ = drive(&f.reactor, f.store.open()).unwrap();
        let alignment = f.store.writer.slabs().alignment().unwrap();
        let page = f.aligned_copy(5, 4096);
        let id = page.ciphertext.envelope().page.clone();
        let before = page.ciphertext.disk_body(alignment).unwrap().to_vec();
        let page_charge = f.admission.used(ResourceClass::Ciphertext);
        f.enqueue(page.clone()).unwrap();
        simulation.inject("writev", fault).unwrap();
        let request = scope(&env);
        // Progress may absorb the device error; it must not publish.
        let _ = drive(&f.reactor, f.store.writer.progress(1, &request));
        assert!(f.store.writer.is_idle());
        assert!(f.store.writer.index().lookup(&id).unwrap().is_none());
        assert_eq!(f.metrics.count(crate::telemetry::Event::DiskPublication), 0);
        assert_eq!(f.metrics.count(crate::telemetry::Event::PersistZeroCopy), 1);
        assert_eq!(f.admission.used(ResourceClass::DirtyCiphertext), 0);
        f.store.writer.slabs().reclaim_idle();
        assert_eq!(f.admission.used(ResourceClass::Ciphertext), page_charge);
        assert_eq!(page.ciphertext.disk_body(alignment).unwrap(), &before[..]);
    }
}

const OTHER_CACHE: &str = "44444444-4444-4444-8444-444444444444";

/// Fixture cache at priority 1 next to `OTHER_CACHE` at 1000, with one
/// indexed page so the fixture cache is over its share.
fn over_share_fixture(env: &racer_io::Env) -> (Fixture, CacheId, CacheId) {
    let over = CacheId(crate::test_support::security::CACHE.into());
    let under = CacheId(OTHER_CACHE.into());
    let f = Fixture::assemble(
        env,
        Directory::new(),
        crate::test_support::availability_for(env, vec![over.clone(), under.clone()]),
    );
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    let definition = |id: &CacheId, priority| racer_wire::control::CacheDefinition {
        id: id.clone(),
        name: id.0.clone(),
        client_socket: "/c".into(),
        origin_socket: "/o".into(),
        priority,
        mode: racer_wire::control::CacheMode::Cached,
        origin: None,
        writes: None,
    };
    f.store
        .writer
        .retention()
        .weights()
        .update(&[definition(&over, 1), definition(&under, 1000)]);
    let resident = f.copy_in(over.clone(), 200, crate::model::PAGE_BYTES as usize);
    f.store
        .writer
        .index()
        .publish(
            resident.ciphertext.envelope().page.clone(),
            catalog::IndexedPage {
                page_size: racer_wire::object::PageSize::DEFAULT,
                metadata: crate::model::VersionMetadata {
                    content_type: None,
                    version: resident.metadata.version.clone(),
                    length: resident.metadata.length,
                },
                key_id: resident.ciphertext.envelope().key_id,
                location: RecordLocation {
                    segment: SegmentId(0),
                    generation: Generation(1),
                    extent: page_alloc::Extent::new(0, 512).unwrap(),
                },
            },
        )
        .unwrap();
    let capacity = f.store.writer.index().disk_capacity();
    assert!(f.store.writer.retention().over_share(&over, capacity));
    assert!(!f.store.writer.retention().over_share(&under, capacity));
    (f, over, under)
}

#[test]
fn full_queue_never_lets_over_share_page_displace_under_share_page() {
    let env = racer_io::Env::host();
    let (f, over, under) = over_share_fixture(&env);
    let hot = f.copy_in(over.clone(), 1, 113);
    let hot_id = hot.ciphertext.envelope().page.clone();
    let kept = f.copy_in(under.clone(), 2, 113);
    let kept_id = kept.ciphertext.envelope().page.clone();
    f.enqueue(kept).unwrap();
    f.enqueue(hot).unwrap();
    // An over-share page cannot displace anything at equal or higher rank.
    assert_eq!(
        f.enqueue(f.copy_in(over.clone(), 3, 113)),
        Err(Error::Overloaded)
    );
    // A cold under-share page displaces the hot over-share page.
    let incoming = f.copy_in(under, 4, 113);
    let incoming_id = incoming.ciphertext.envelope().page.clone();
    f.enqueue(incoming).unwrap();
    assert!(f.store.writer.copy_only(&hot_id).unwrap().is_none());
    assert!(f.store.writer.copy_only(&kept_id).unwrap().is_some());
    assert!(f.store.writer.copy_only(&incoming_id).unwrap().is_some());
}

#[test]
fn write_order_and_ciphertext_reclaim_put_under_share_first() {
    let env = racer_io::Env::host();
    let (f, over, under) = over_share_fixture(&env);
    f.reactor.init().expect("queue tests require io_uring");
    let first = f.copy_in(over, 1, 113);
    let first_id = first.ciphertext.envelope().page.clone();
    let second = f.copy_in(under, 2, 113);
    let second_id = second.ciphertext.envelope().page.clone();
    f.enqueue(first).unwrap();
    f.enqueue(second).unwrap();
    // Reclaim releases the over-share copy first.
    assert!(f.store.writer.reclaim_ciphertext(None, 1) > 0);
    assert!(f.store.writer.copy_only(&first_id).unwrap().is_none());
    assert!(f.store.writer.copy_only(&second_id).unwrap().is_some());
    drive(&f.reactor, f.store.writer.progress(1, &scope(&env))).unwrap();
    assert!(f.store.writer.index().lookup(&second_id).unwrap().is_some());
}

#[test]
fn optional_admission_pressure_requires_over_share_and_reserved_free_segments() {
    let env = racer_io::Env::host();
    let (f, over, under) = over_share_fixture(&env);
    let writer = &f.store.writer;
    assert!(f.segments.free_count() > 1);
    assert!(!writer.over_share_under_pressure(&over));
    let _filled = f.segments.append(512).unwrap();
    while f.segments.free_count() > 1 {
        drop(f.segments.append(32 * 1024 * 1024).unwrap());
    }
    assert!(writer.over_share_under_pressure(&over));
    assert!(!writer.over_share_under_pressure(&under));
}

fn cache_definition(id: &str, name: &str) -> racer_wire::control::CacheDefinition {
    racer_wire::control::CacheDefinition {
        id: CacheId(id.into()),
        name: name.into(),
        client_socket: "/c".into(),
        origin_socket: "/o".into(),
        priority: 1,
        mode: racer_wire::control::CacheMode::Cached,
        origin: None,
        writes: None,
    }
}

fn cache_disk(id: &str, resident: u64, share: u64) -> crate::retention::CacheDisk {
    crate::retention::CacheDisk {
        cache: CacheId(id.into()),
        resident_bytes: resident,
        share_bytes: share,
    }
}

#[test]
fn cache_disk_samples_label_by_name_and_drop_unpublished_caches() {
    let caches = [
        cache_definition("uid-b", "logs"),
        cache_definition("uid-a", "models"),
        cache_definition("uid-c", "empty"),
    ];
    let samples = super::cache_disk_samples(
        &caches,
        vec![
            cache_disk("uid-a", 900, 800),
            cache_disk("uid-b", 50, 200),
            cache_disk("uid-c", 0, 300),
            cache_disk("uid-removed", 70, 0),
        ],
    );
    let got: Vec<_> = samples
        .iter()
        .map(|s| (s.cache.to_string(), s.resident, s.share))
        .collect();
    assert_eq!(
        got,
        vec![
            ("models".to_string(), 900, 800),
            ("logs".to_string(), 50, 200),
            ("empty".to_string(), 0, 300),
        ]
    );
}

#[test]
fn cache_disk_samples_handle_empty_inputs() {
    assert!(super::cache_disk_samples(&[], vec![cache_disk("uid-a", 1, 2)]).is_empty());
    assert!(super::cache_disk_samples(&[cache_definition("uid-a", "a")], vec![]).is_empty());
}

#[test]
fn cache_disk_samples_scale_to_large_catalogs() {
    // Regression input for the old linear catalog search per sample, which
    // made about 50 million id compares at this size. The map join makes one
    // pass over each input. Reversed usage order checks that every lookup is
    // by id, not by position.
    const CACHES: usize = 10_000;
    let caches: Vec<_> = (0..CACHES)
        .map(|i| cache_definition(&format!("uid-{i:05}"), &format!("cache-{i}")))
        .collect();
    let usage: Vec<_> = (0..CACHES)
        .rev()
        .map(|i| cache_disk(&format!("uid-{i:05}"), i as u64, 1))
        .collect();
    let samples = super::cache_disk_samples(&caches, usage);
    assert_eq!(samples.len(), CACHES);
    for (sample, i) in samples.iter().zip((0..CACHES).rev()) {
        assert_eq!(&*sample.cache, format!("cache-{i}"));
        assert_eq!(sample.resident, i as u64);
    }
}

/// Owned reservation reclaim follows the full-queue share rule: an unheld
/// over-share incoming page only takes over-share optional writes. Held or
/// under-share incoming pages may take any optional write, and the share
/// classification is current, so a live reweight changes eligibility.
#[test]
fn owned_reclaim_never_lets_unheld_over_share_page_take_under_share_write() {
    let env = racer_io::Env::host();
    let (f, over, under) = over_share_fixture(&env);
    let writer = &f.store.writer;
    let incoming = f
        .copy_in(over.clone(), 9, 113)
        .ciphertext
        .envelope()
        .page
        .clone();
    let owner = incoming.clone();
    writer
        .retention()
        .set_ownership(Rc::new(move |page| page == &owner));
    let kept = f.copy_in(under.clone(), 1, 113);
    let kept_id = kept.ciphertext.envelope().page.clone();
    f.enqueue(kept).unwrap();
    let dirty = f.admission.used(ResourceClass::DirtyCiphertext);
    // Failure: the only optional write is under share, so nothing is freed.
    assert_eq!(
        writer.reclaim_optional_for_owned(&incoming, None, usize::MAX, usize::MAX),
        0
    );
    assert!(writer.copy_only(&kept_id).unwrap().is_some());
    assert_eq!(writer.discarded_count(), 0);
    assert_eq!(f.admission.used(ResourceClass::DirtyCiphertext), dirty);
    // Success: an over-share optional write is replaced, the under-share one stays.
    let victim = f.copy_in(over.clone(), 2, 113);
    let victim_id = victim.ciphertext.envelope().page.clone();
    f.enqueue(victim).unwrap();
    assert_eq!(
        writer.reclaim_optional_for_owned(&incoming, None, usize::MAX, usize::MAX),
        1
    );
    assert!(writer.copy_only(&victim_id).unwrap().is_none());
    assert!(writer.copy_only(&kept_id).unwrap().is_some());
    assert_eq!(writer.discarded_count(), 1);
    assert_eq!(f.admission.used(ResourceClass::DirtyCiphertext), dirty);
    // A held incoming page is exempt, as in the full-queue path.
    let until = racer_io::Clock::host().wall_now() + Duration::from_secs(60);
    writer
        .index()
        .reserve_hold(&incoming.version, 1, until)
        .unwrap();
    assert_eq!(writer.reclaim_optional_for_owned(&incoming, None, 1, 0), 1);
    assert!(writer.copy_only(&kept_id).unwrap().is_none());
    assert_eq!(writer.pending_count(), 0);
    // Live reweight: once the incoming cache is under share, it may take an
    // under-share optional write without being held.
    let unheld = f
        .copy_in(over.clone(), 10, 113)
        .ciphertext
        .envelope()
        .page
        .clone();
    let owner = unheld.clone();
    writer
        .retention()
        .set_ownership(Rc::new(move |page| page == &owner));
    let other = f.copy_in(under.clone(), 3, 113);
    let other_id = other.ciphertext.envelope().page.clone();
    f.enqueue(other).unwrap();
    assert_eq!(writer.reclaim_optional_for_owned(&unheld, None, 1, 0), 0);
    let definition = |id: &CacheId, priority| racer_wire::control::CacheDefinition {
        id: id.clone(),
        name: id.0.clone(),
        client_socket: "/c".into(),
        origin_socket: "/o".into(),
        priority,
        mode: racer_wire::control::CacheMode::Cached,
        origin: None,
        writes: None,
    };
    writer
        .retention()
        .weights()
        .update(&[definition(&over, 1000), definition(&under, 1)]);
    let capacity = writer.index().disk_capacity();
    assert!(!writer.retention().over_share(&over, capacity));
    assert_eq!(writer.reclaim_optional_for_owned(&unheld, None, 1, 0), 1);
    assert!(writer.copy_only(&other_id).unwrap().is_none());
    assert_eq!(writer.pending_count(), 0);
    assert_eq!(f.admission.used(ResourceClass::DirtyCiphertext), 0);
}

/// A fill can resume after the snapshot purge for a cache that switched to
/// passthrough, and a write can be in flight across the switch. The writer
/// rechecks the mode at enqueue and at index publication, so neither lands on
/// disk.
#[test]
fn passthrough_cache_never_enqueues_or_publishes_to_disk() {
    use racer_wire::control::CacheMode;
    let simulation = racer_io::sim::SimOs::new();
    let env = racer_io::Env::sim(&simulation, racer_io::WorkerCtx::host());
    let availability = crate::test_support::availability(&env);
    let f = Fixture::assemble(&env, Directory::new(), availability.clone());
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().unwrap();
    let index = f.store.writer.index().clone();
    for mode in [CacheMode::PassthroughPeers, CacheMode::PassthroughLocal] {
        let copy = f.copy(1, 113);
        let id = copy.ciphertext.envelope().page.clone();
        let cache = id.version.object.cache.clone();
        availability.publish_modes(&env, vec![(cache.clone(), CacheMode::Cached)]);
        f.store.writer.remove_cache(&cache).unwrap();
        // Queued while cached, then the mode switches before the write
        // publishes. The index publication must refuse it.
        f.enqueue(copy.clone()).unwrap();
        assert_eq!(f.store.writer.pending_count(), 1);
        availability.publish_modes(&env, vec![(cache.clone(), mode)]);
        assert!(f.store.writer.copy_only(&id).unwrap().is_none(), "{mode:?}");
        drive(&f.reactor, f.store.writer.progress(8, &scope(&env))).unwrap();
        assert!(index.lookup(&id).unwrap().is_none(), "{mode:?}");
        // After the purge, a resumed fill cannot enqueue at all.
        f.store.writer.remove_cache(&cache).unwrap();
        assert_eq!(f.enqueue(copy), Err(Error::Unavailable), "{mode:?}");
        assert_eq!(f.store.writer.pending_count(), 0, "{mode:?}");
        assert!(index.lookup(&id).unwrap().is_none(), "{mode:?}");
    }
}
#[test]
fn warm_disk_reads_reuse_pooled_buffers_charged_to_pool_class() {
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().unwrap();
    let copy = f.copy(1, 113);
    let id = copy.ciphertext.envelope().page.clone();
    f.enqueue(copy).unwrap();
    drive(&f.reactor, f.store.writer.progress(1, &scope(&env))).unwrap();
    // The written copy's pooled buffer is idle now; start from an empty pool.
    f.store.reader.buffers.shed_disk_buffers();
    let read = || {
        drive(&f.reactor, f.store.reader.read(&id, &scope(&env)))
            .unwrap()
            .unwrap()
    };
    let first = read();
    let pointer = first.ciphertext.bytes().as_ptr();
    assert_eq!(f.admission.used(ResourceClass::Pool), 0);
    drop(first);
    // The released read buffer is idle in the pool, charged to the Pool class
    // instead of the reader's Ciphertext reservation.
    let idle = f.store.reader.buffers.disk_idle_bytes();
    assert!(idle > 0);
    assert_eq!(f.admission.used(ResourceClass::Pool), idle);
    let second = read();
    assert_eq!(second.ciphertext.bytes().as_ptr(), pointer);
    assert_eq!(f.admission.used(ResourceClass::Pool), 0);
    drop(second);
    // Memory pressure discards idle storage and releases its charge.
    assert_eq!(f.store.reader.buffers.shed_disk_buffers(), idle);
    assert_eq!(f.admission.used(ResourceClass::Pool), 0);
    // A shed buffer stays mapped (cold) and is reused by the next read.
    let third = read();
    assert_eq!(third.ciphertext.bytes(), read().ciphertext.bytes());
}
#[test]
fn drain_sleeps_while_progress_is_busy_and_wakes_when_it_ends() {
    let env = racer_io::Env::host();
    struct Wakes(std::sync::atomic::AtomicUsize);
    impl futures::task::ArcWake for Wakes {
        fn wake_by_ref(this: &std::sync::Arc<Self>) {
            this.0.fetch_add(1, Ordering::Relaxed);
        }
    }
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().unwrap();
    f.enqueue(f.copy(1, 64)).unwrap();
    let request = scope(&env);
    let mut write = f.store.writer.progress(1, &request);
    let mut idle = Context::from_waker(futures::task::noop_waker_ref());
    assert!(write.as_mut().poll(&mut idle).is_pending());
    let wakes = std::sync::Arc::new(Wakes(Default::default()));
    let waker = futures::task::waker(wakes.clone());
    let mut cx = Context::from_waker(&waker);
    let mut drain = f.store.writer.drain(&request);
    for _ in 0..3 {
        assert!(drain.as_mut().poll(&mut cx).is_pending());
    }
    // Pending without a self-wake: the old loop woke itself on every poll.
    assert_eq!(wakes.0.load(Ordering::Relaxed), 0);
    drive(&f.reactor, write).unwrap();
    assert!(wakes.0.load(Ordering::Relaxed) >= 1);
    drive(&f.reactor, drain).unwrap();
    assert!(f.store.writer.is_idle());
}

#[test]
fn pending_metadata_follows_queue_membership_per_version() {
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().unwrap();
    let first = f.copy(1, 64);
    let version = first.metadata.version.clone();
    let expected = first.metadata.immutable();
    assert!(f.store.writer.metadata(&version).unwrap().is_none());
    f.enqueue(first).unwrap();
    assert_eq!(f.store.writer.metadata(&version).unwrap(), Some(expected));
    let entry = f.store.writer.pending.borrow().versions[&version].pages;
    assert_eq!(entry, 1);
    assert_eq!(f.store.writer.discard_unsubmitted(), 1);
    assert!(f.store.writer.metadata(&version).unwrap().is_none());
    assert!(f.store.writer.pending.borrow().versions.is_empty());
    f.enqueue(f.copy(2, 64)).unwrap();
    f.store.writer.remove_cache(&version.object.cache).unwrap();
    assert!(f.store.writer.pending.borrow().versions.is_empty());
}
#[test]
fn retention_sweep_drops_pages_whose_key_left_the_keyring() {
    use crate::control::for_caches;
    use crate::memory::MemoryCache;
    use crate::memory::tests::bundle_for;
    use crate::test_support::security::keys;
    use crate::test_support::security::rotation_bundle;
    let env = racer_io::Env::host();

    let keys = Rc::new(keys(&env));
    let cache = CacheId(crate::test_support::security::CACHE.into());
    let availability = for_caches(&env, keys.clone(), vec![cache]);
    let f = Fixture::assemble(&env, Directory::new(), availability.clone());
    let memory = MemoryCache::new(f.pool.clone(), availability);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    f.reactor.init().unwrap();
    let index = f.store.writer.index();
    for number in 1..=3 {
        let copy = f.copy(number, 3);
        let page = bundle_for(&f.admission, copy.metadata.immutable());
        f.enqueue(copy).unwrap();
        drive(&f.reactor, f.store.writer.progress(1, &scope(&env))).unwrap();
        memory.publish(page).unwrap();
    }
    // The first pass after startup finds every key still installed.
    assert_eq!(memory.sweep_unavailable(1), 0);
    assert_eq!(index.sweep_unavailable(8), 0);
    assert_eq!(memory.resident().len(), 3);
    assert_eq!(index.snapshot().unwrap().entries.len(), 3);
    // Retiring the page key starts a new pass that removes the pages in
    // bounded batches, without a lookup touching them first.
    let mut next = rotation_bundle(2, (*keys.peer_trust_roots().unwrap()).clone());
    next.cache_keys.clear();
    keys.install(next).unwrap();
    assert_eq!(index.sweep_unavailable(2), 2);
    assert_eq!(index.snapshot().unwrap().entries.len(), 1);
    assert_eq!(index.sweep_unavailable(2), 1);
    assert_eq!(index.sweep_unavailable(2), 0);
    assert!(index.snapshot().unwrap().entries.is_empty());
    let mut removed = 0;
    for _ in 0..4 {
        removed += memory.sweep_unavailable(1);
    }
    assert_eq!(removed, 3);
    assert!(memory.resident().is_empty());
}

/// Pools aligned only to a 512-byte device unit pad bodies short of the 4 KiB
/// record unit, so every persist fell back to a copy. Pools aligned with
/// `record_alignment` produce bodies persist writes in place.
#[test]
fn record_alignment_pads_pool_bodies_to_the_record_unit() {
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let device = Alignment::new(512, 512, 512).unwrap();
    let record = record_alignment(device).unwrap();
    assert_eq!(record.length(), CIPHERTEXT_ALIGNMENT);
    assert_eq!((record.memory(), record.offset()), (512, 512));
    let page = |alignment| {
        let pool = BufferPool::with_alignment(f.admission.clone(), alignment);
        let owned = f.copy(5, 100);
        let cache = &owned.metadata.version.object.cache;
        let capacity = pool.aligned_capacity(116).unwrap();
        let reservation = f
            .admission
            .reserve(Some(cache), ResourceClass::Ciphertext, capacity)
            .unwrap();
        let mut buffer = pool.aligned_ciphertext(reservation, 116).unwrap();
        buffer.as_mut_slice().fill(5);
        let ciphertext = pool
            .aligned_ciphertext_page(buffer, owned.ciphertext.envelope().clone())
            .unwrap();
        CiphertextCopy {
            metadata: owned.metadata,
            ciphertext,
        }
    };
    assert!(zero_copy_body(&page(device), device).unwrap().is_none());
    assert!(zero_copy_body(&page(record), device).unwrap().is_some());
    // A 4 KiB device is already at the record unit.
    let default = crate::memory::default_disk_alignment();
    assert_eq!(record_alignment(default).unwrap(), default);
}

#[test]
fn write_failure_causes_map_to_distinct_discard_reasons() {
    use crate::store::WriteFailure;
    use crate::telemetry::Event;
    assert_eq!(WriteFailure::classify(Error::Io), WriteFailure::Io);
    assert_eq!(WriteFailure::classify(Error::Os(5)), WriteFailure::Io);
    // A full filesystem under a sparse slab is out of space, not a device fault.
    assert_eq!(
        WriteFailure::classify(Error::Os(libc::ENOSPC)),
        WriteFailure::NoSpace
    );
    assert_eq!(
        WriteFailure::classify(Error::Overloaded),
        WriteFailure::Other
    );
    assert_eq!(
        WriteFailure::classify(Error::Unavailable),
        WriteFailure::Other
    );
    assert!(matches!(
        WriteFailure::NoSpace.event(),
        Event::DirtyDiscardWriteFailedNoSpace
    ));
    assert!(matches!(
        WriteFailure::IndexFull.event(),
        Event::DirtyDiscardWriteFailedIndexFull
    ));
    assert!(matches!(
        WriteFailure::Io.event(),
        Event::DirtyDiscardWriteFailedIo
    ));
    assert!(matches!(
        WriteFailure::Other.event(),
        Event::DirtyDiscardWriteFailed
    ));
}

#[test]
fn ciphertext_held_reports_staging_exclusive_and_writer_only_pins() {
    let env = racer_io::Env::host();
    let f = Fixture::new(&env);
    let _ = futures::executor::block_on(f.store.open()).unwrap();
    assert_eq!(f.store.writer.ciphertext_held(), (0, 0));
    let copy = f.copy(1, 3);
    let id = copy.ciphertext.envelope().page.clone();
    let exclusive = copy.ciphertext.inner.reservation().amount();
    f.enqueue(copy).unwrap();
    // The queued copy is the only pin, so the writer owns its whole charge.
    let (staging, owned) = f.store.writer.ciphertext_held();
    assert_eq!(owned, exclusive);
    assert_eq!(
        staging,
        f.store.writer.pending.borrow()[&id].staging_bytes()
    );
    // A page shared with another owner is not counted as the writer's own,
    // and the writer is its only other pin.
    let metadata = f.copy(2, 3).metadata.immutable();
    let shared = crate::memory::tests::bundle_for(&f.admission, metadata);
    f.enqueue(shared.copy()).unwrap();
    let page = shared.plaintext.page().clone();
    assert_eq!(f.store.writer.ciphertext_held().1, exclusive);
    assert!(f.store.writer.pins_only_writer(&page, &shared.ciphertext));
    let reader = shared.ciphertext.clone();
    assert!(!f.store.writer.pins_only_writer(&page, &shared.ciphertext));
    drop(reader);
    assert!(!f.store.writer.pins_only_writer(&id, &shared.ciphertext));
}

mod written {
    //! Durable written pages: segments, barriers, journal, and recovery.
    use super::*;
    use crate::store::writes::LostReason;
    use crate::store::writes::WriteRecovery;
    use crate::store::writes::WrittenEntry;
    use racer_core::write::SessionId;
    use racer_io::sim::Fault;
    use racer_io::sim::SimOs;
    use std::time::SystemTime;

    const LAYOUT: [u8; 32] = [7; 32];
    const COMPACT: u64 = 64 << 20;

    fn sim() -> (SimOs, racer_io::Env) {
        let simulation = SimOs::new();
        let env = racer_io::Env::sim(&simulation, racer_io::WorkerCtx::host());
        (simulation, env)
    }

    fn hold() -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(4_000_000_000)
    }

    fn opened(env: &racer_io::Env) -> Fixture {
        let f = Fixture::new(env);
        open(&f);
        f
    }

    fn open(f: &Fixture) {
        let _ = futures::executor::block_on(f.store.open()).unwrap();
        f.reactor.init().unwrap();
    }

    fn recover(f: &Fixture, env: &racer_io::Env, layout: [u8; 32], compact: u64) -> WriteRecovery {
        drive(
            &f.reactor,
            f.store
                .writer
                .recover_written(&f._directory.0, layout, compact, &scope(env)),
        )
        .unwrap()
    }

    fn persist(f: &Fixture, env: &racer_io::Env, copy: CiphertextCopy) -> Result<WrittenEntry> {
        drive(
            &f.reactor,
            f.store
                .writer
                .persist_written(copy, SessionId([1; 16]), hold(), &scope(env)),
        )
    }

    fn read(f: &Fixture, env: &racer_io::Env, id: &PageId) -> Option<Vec<u8>> {
        drive(&f.reactor, f.store.reader.read(id, &scope(env)))
            .unwrap()
            .map(|copy| copy.ciphertext.bytes().to_vec())
    }

    fn id(copy: &CiphertextCopy) -> PageId {
        copy.ciphertext.envelope().page.clone()
    }

    use std::time::UNIX_EPOCH;

    /// A rekey writes the page under the new key as a new record, keeps its
    /// session and hold, moves the pin, and survives a restart; it refuses a
    /// copy under the current key and pages not written here.
    #[test]
    fn rekey_replaces_the_record_and_moves_the_pin() {
        use crate::test_support::security::keys;
        use crate::test_support::security::rotation_bundle;
        use racer_wire::control::CacheKeyPurpose;
        use racer_wire::control::CacheKeyState;
        let (simulation, env) = sim();
        let keys = Rc::new(keys(&env));
        let roots = (*keys.peer_trust_roots().unwrap()).clone();
        let cache = CacheId(crate::test_support::security::CACHE.into());
        let availability = crate::control::for_caches(&env, keys.clone(), vec![cache.clone()]);
        let f = Fixture::assemble(&env, Directory::new(), availability);
        open(&f);
        recover(&f, &env, LAYOUT, COMPACT);
        let copy = f.copy(1, 100);
        let page = id(&copy);
        let old_key = copy.ciphertext.envelope().key_id;
        let before = persist(&f, &env, copy.clone()).unwrap();
        let rekey = |copy: CiphertextCopy| {
            drive(&f.reactor, f.store.writer.rekey_written(copy, &scope(&env)))
        };
        // The current key: nothing to do.
        assert_eq!(rekey(copy.clone()).err(), Some(Error::InvalidRequest));
        // Rotate: generation 2 is active, generation 1 decrypt-only.
        let mut bundle = rotation_bundle(2, roots);
        let mut old = None;
        for record in &bundle.cache_keys {
            if record.key.purpose == CacheKeyPurpose::Page {
                old = Some(record.key.clone());
            }
        }
        let new_key = old.unwrap().id;
        bundle
            .cache_keys
            .push(racer_wire::control::CacheEncryptionKey::new(
                racer_wire::control::CacheKeyRef {
                    cache: cache.clone(),
                    id: old_key,
                    purpose: CacheKeyPurpose::Page,
                },
                CacheKeyState::Decrypt,
                zeroize::Zeroizing::new([7; 32]),
            ));
        keys.install(bundle).unwrap();
        let mut fresh = f.copy(1, 100);
        std::sync::Arc::get_mut(&mut fresh.ciphertext.inner)
            .unwrap()
            .envelope
            .key_id = new_key;
        let after = rekey(fresh.clone()).unwrap().unwrap();
        assert_ne!(after.location, before.location);
        assert_eq!(after.session, before.session);
        assert_eq!(after.hold_until, before.hold_until);
        let index = f.store.writer.index();
        let indexed = index.lookup(&page).unwrap().unwrap();
        assert_eq!(indexed.location, after.location);
        assert_eq!(indexed.key_id, new_key);
        assert_eq!(f.store.writer.written(&page), Some(after.clone()));
        if after.location.segment != before.location.segment {
            assert_eq!(index.segment_pins(before.location.segment), 0);
        }
        assert_eq!(index.segment_pins(after.location.segment), 1);
        assert_eq!(f.store.writer.written_pages().len(), 1);
        // A page not written here is not rekeyed.
        let mut other = f.copy(2, 100);
        std::sync::Arc::get_mut(&mut other.ciphertext.inner)
            .unwrap()
            .envelope
            .key_id = new_key;
        assert_eq!(rekey(other).unwrap(), None);
        // The journal replays the new record.
        let f = f.restart_after(&env, || simulation.disk().crash().unwrap());
        open(&f);
        let recovered = recover(&f, &env, LAYOUT, COMPACT);
        assert!(recovered.lost.is_empty(), "{:?}", recovered.lost);
        assert_eq!(
            f.store.writer.written(&page).map(|e| e.location),
            Some(after.location)
        );
    }

    /// A node restarts before its keyring arrives. Its written pages are
    /// restored and indexed anyway, a key sweep does not drop them, and they
    /// read once the keys are installed. Before the fix they were reported
    /// `unindexed` and stayed pinned but unreadable until hold expiry.
    #[test]
    fn written_pages_recovered_before_the_keyring_read_once_it_arrives() {
        use crate::test_support::security::empty_keys;
        use crate::test_support::security::initial_bundle;
        let (simulation, env) = sim();
        let cache = CacheId(crate::test_support::security::CACHE.into());
        let f = opened(&env);
        recover(&f, &env, LAYOUT, COMPACT);
        let copy = f.copy(1, 100);
        let page = id(&copy);
        let entry = persist(&f, &env, copy).unwrap();
        let keys = Rc::new(empty_keys(&env));
        let availability = crate::control::for_caches(&env, keys.clone(), vec![cache.clone()]);
        let f = f.restart_with(&env, || simulation.disk().crash().unwrap(), availability);
        open(&f);
        let recovered = recover(&f, &env, LAYOUT, COMPACT);
        assert_eq!(recovered.restored, vec![page.clone()]);
        assert!(recovered.unindexed.is_empty() && recovered.lost.is_empty());
        let index = f.store.writer.index();
        // Not readable without its key, and not swept for lacking it.
        assert!(index.lookup(&page).unwrap().is_none());
        assert_eq!(index.sweep_unavailable(64), 0);
        keys.install(initial_bundle(&[cache])).unwrap();
        assert_eq!(index.sweep_unavailable(64), 0);
        assert_eq!(
            index.lookup(&page).unwrap().unwrap().location,
            entry.location
        );
        assert_eq!(read(&f, &env, &page), Some(vec![1; 116]));
    }

    #[test]
    fn writes_need_a_recovered_journal() {
        let (_simulation, env) = sim();
        let f = opened(&env);
        assert_eq!(persist(&f, &env, f.copy(1, 100)), Err(Error::Unavailable));
        assert!(f.store.writer.write_journal().is_none());
        recover(&f, &env, LAYOUT, COMPACT);
        assert_eq!(
            drive(
                &f.reactor,
                f.store
                    .writer
                    .recover_written(&f._directory.0, LAYOUT, COMPACT, &scope(&env))
            )
            .err(),
            Some(Error::InvalidConfiguration)
        );
    }

    #[test]
    fn durable_written_page_is_pinned_readable_and_survives_a_crash_and_cold_start() {
        let (simulation, env) = sim();
        let f = opened(&env);
        let empty = recover(&f, &env, LAYOUT, COMPACT);
        assert!(empty.restored.is_empty() && empty.lost.is_empty());
        let copy = f.copy(1, 100);
        let page = id(&copy);
        let cache = page.version.object.cache.clone();
        let entry = persist(&f, &env, copy.clone()).unwrap();
        assert_eq!(read(&f, &env, &page), Some(vec![1; 116]));
        let index = f.store.writer.index();
        assert_eq!(
            index.lookup(&page).unwrap().unwrap().location,
            entry.location
        );
        assert_eq!(index.segment_pins(entry.location.segment), 1);
        assert!(!index.can_evict(entry.location.segment));
        assert_eq!(f.store.writer.dirty_bytes(&cache), entry.disk_bytes);
        assert_eq!(f.store.writer.written(&page), Some(entry.clone()));
        assert_eq!(
            f.store.writer.written_pages(),
            vec![(page.clone(), entry.clone())]
        );
        let journal = f.store.writer.write_journal().unwrap();
        assert_eq!(journal.barriers(), 1);
        // Idempotent: a repeated store only extends the hold.
        let later = hold() + Duration::from_secs(60);
        let again = drive(
            &f.reactor,
            f.store
                .writer
                .persist_written(copy, SessionId([1; 16]), later, &scope(&env)),
        )
        .unwrap();
        assert_eq!(again.location, entry.location);
        assert_eq!(again.hold_until, later);
        assert_eq!(index.segment_pins(entry.location.segment), 1);
        assert_eq!(f.store.writer.dirty_bytes(&cache), entry.disk_bytes);
        drop(journal);

        // Power loss with no checkpoint: a cold start restores from the journal.
        let f = f.restart_after(&env, || simulation.disk().crash().unwrap());
        open(&f);
        let recovered = recover(&f, &env, LAYOUT, COMPACT);
        assert_eq!(recovered.restored, vec![page.clone()]);
        assert!(recovered.lost.is_empty() && recovered.unindexed.is_empty());
        assert_eq!(read(&f, &env, &page), Some(vec![1; 116]));
        let restored = f.store.writer.written(&page).unwrap();
        assert_eq!(restored.location, entry.location);
        assert_eq!(restored.hold_until, later);
        assert_eq!(f.store.writer.dirty_bytes(&cache), entry.disk_bytes);
        let index = f.store.writer.index();
        assert_eq!(index.segment_pins(entry.location.segment), 1);
        assert_eq!(
            f.segments.state(entry.location.segment).unwrap(),
            SegmentState::Sealed
        );
        // The adopted segment is never handed out again while live.
        let other = persist(&f, &env, f.copy(2, 100)).unwrap();
        assert_ne!(other.location.extent, entry.location.extent);
    }

    #[test]
    fn fsync_failure_fails_the_write_journals_nothing_and_loses_only_that_page() {
        let (simulation, env) = sim();
        let f = opened(&env);
        recover(&f, &env, LAYOUT, COMPACT);
        let kept = f.copy(1, 100);
        let kept_id = id(&kept);
        persist(&f, &env, kept).unwrap();
        let failed = f.copy(2, 100);
        let failed_id = id(&failed);
        simulation.inject("fsync", Fault::Errno(libc::EIO)).unwrap();
        assert!(persist(&f, &env, failed).is_err());
        let journal = f.store.writer.write_journal().unwrap();
        assert!(
            journal.failure().is_some(),
            "a failed barrier poisons the journal"
        );
        assert_eq!(journal.state().pages.len(), 1);
        assert!(f.store.writer.written(&failed_id).is_none());
        assert!(f.store.writer.index().lookup(&failed_id).unwrap().is_none());
        // Later writes fail until the worker restarts.
        assert!(persist(&f, &env, f.copy(3, 100)).is_err());
        drop(journal);
        let f = f.restart_after(&env, || simulation.disk().crash().unwrap());
        open(&f);
        let recovered = recover(&f, &env, LAYOUT, COMPACT);
        assert_eq!(recovered.restored, vec![kept_id.clone()]);
        assert!(
            recovered.lost.is_empty(),
            "an unjournaled page is not reported"
        );
        assert!(read(&f, &env, &failed_id).is_none());
        assert_eq!(read(&f, &env, &kept_id), Some(vec![1; 116]));
        persist(&f, &env, f.copy(3, 100)).unwrap();
    }

    #[test]
    fn torn_journal_tail_is_dropped_and_rewritten() {
        let (simulation, env) = sim();
        let f = opened(&env);
        recover(&f, &env, LAYOUT, COMPACT);
        let copy = f.copy(1, 100);
        let page = id(&copy);
        persist(&f, &env, copy).unwrap();
        let path = f
            ._directory
            .0
            .join(crate::store::journal::DIRECTORY)
            .join(crate::store::journal::file_name(0));
        let f = f.restart_after(&env, || {
            let mut bytes = simulation.read_file(&path).unwrap();
            bytes.extend_from_slice(&[0, 0, 1, 0, 1, 2, 3]);
            simulation.write_file(&path, &bytes).unwrap();
        });
        open(&f);
        let recovered = recover(&f, &env, LAYOUT, COMPACT);
        assert_eq!(recovered.torn_bytes, 7);
        assert_eq!(recovered.restored, vec![page]);
        let journal = f.store.writer.write_journal().unwrap();
        let bytes = simulation.read_file(&path).unwrap();
        assert_eq!(bytes.len() as u64, journal.len());
        assert_eq!(journal.fold_file(&bytes).torn_bytes, 0);
    }

    #[test]
    fn geometry_change_reports_every_page_lost_and_keeps_sessions() {
        let (_simulation, env) = sim();
        let f = opened(&env);
        recover(&f, &env, LAYOUT, COMPACT);
        let copy = f.copy(1, 100);
        let page = id(&copy);
        persist(&f, &env, copy).unwrap();
        let journal = f.store.writer.write_journal().unwrap();
        drive(
            &f.reactor,
            journal.append(
                racer_core::write::JournalRecord::Abort {
                    cache: "other".into(),
                    key: [0; 32],
                    etag: "\"x\"".into(),
                },
                None,
            ),
        )
        .unwrap();
        drop(journal);
        let f = f.restart(&env);
        open(&f);
        let recovered = recover(&f, &env, [8; 32], COMPACT);
        assert!(recovered.restored.is_empty());
        assert_eq!(recovered.lost.len(), 1);
        assert_eq!(recovered.lost[0].page, Some(page.clone()));
        assert_eq!(recovered.lost[0].reason, LostReason::LayoutChanged);
        assert!(f.store.writer.written_pages().is_empty());
        assert!(read(&f, &env, &page).is_none());
        // The rewritten journal is bound to the new layout and lists nothing.
        let f = f.restart(&env);
        open(&f);
        let recovered = recover(&f, &env, [8; 32], COMPACT);
        assert!(recovered.lost.is_empty() && recovered.restored.is_empty());
    }

    #[test]
    fn corrupt_record_header_is_reported_lost_and_unpinned() {
        let (simulation, env) = sim();
        let f = opened(&env);
        recover(&f, &env, LAYOUT, COMPACT);
        let copy = f.copy(1, 100);
        let page = id(&copy);
        let entry = persist(&f, &env, copy).unwrap();
        let slab = f._directory.0.join("worker-0-slab-0.dat");
        let f = f.restart_after(&env, || {
            simulation
                .disk()
                .corrupt(
                    &slab,
                    entry.location.extent.offset() + 40,
                    &[0xff; 4],
                    racer_io::sim::DiskState::Both,
                )
                .unwrap();
        });
        open(&f);
        let recovered = recover(&f, &env, LAYOUT, COMPACT);
        assert!(recovered.restored.is_empty());
        assert_eq!(recovered.lost.len(), 1);
        assert_eq!(recovered.lost[0].page, Some(page.clone()));
        assert_eq!(recovered.lost[0].reason, LostReason::Corrupt);
        assert!(read(&f, &env, &page).is_none());
        assert_eq!(
            f.store.writer.index().segment_pins(entry.location.segment),
            0
        );
        // Lost pages are dropped from the journal; the next start is clean.
        let f = f.restart(&env);
        open(&f);
        let recovered = recover(&f, &env, LAYOUT, COMPACT);
        assert!(recovered.lost.is_empty() && recovered.restored.is_empty());
    }

    #[test]
    fn release_keeps_the_page_readable_and_drop_removes_it() {
        let (_simulation, env) = sim();
        let f = opened(&env);
        recover(&f, &env, LAYOUT, COMPACT);
        let a = f.copy(1, 100);
        let b = f.copy(2, 100);
        let (a_id, b_id) = (id(&a), id(&b));
        let cache = a_id.version.object.cache.clone();
        let a_entry = persist(&f, &env, a).unwrap();
        let b_entry = persist(&f, &env, b).unwrap();
        assert_eq!(a_entry.location.segment, b_entry.location.segment);
        let segment = a_entry.location.segment;
        let index = f.store.writer.index();
        assert_eq!(index.segment_pins(segment), 2);
        assert!(drive(&f.reactor, f.store.writer.release_written(&a_id)).unwrap());
        assert!(!drive(&f.reactor, f.store.writer.release_written(&a_id)).unwrap());
        assert_eq!(read(&f, &env, &a_id), Some(vec![1; 116]));
        assert_eq!(index.segment_pins(segment), 1);
        assert!(!index.can_evict(segment));
        assert_eq!(f.store.writer.dirty_bytes(&cache), b_entry.disk_bytes);
        assert!(drive(&f.reactor, f.store.writer.drop_written(&b_id)).unwrap());
        assert!(read(&f, &env, &b_id).is_none());
        assert_eq!(index.segment_pins(segment), 0);
        assert!(index.can_evict(segment));
        assert_eq!(f.store.writer.dirty_bytes(&cache), 0);
        assert!(f.store.writer.written_pages().is_empty());
        // Released pages are not restored as written after a restart.
        let f = f.restart(&env);
        open(&f);
        let recovered = recover(&f, &env, LAYOUT, COMPACT);
        assert!(recovered.restored.is_empty() && recovered.lost.is_empty());
    }

    #[test]
    fn hold_deadlines_set_extend_and_expire() {
        let (_simulation, env) = sim();
        let f = opened(&env);
        recover(&f, &env, LAYOUT, COMPACT);
        let copy = f.copy(1, 100);
        let page = id(&copy);
        persist(&f, &env, copy).unwrap();
        let soon = UNIX_EPOCH + Duration::from_secs(1_000);
        assert!(f.store.writer.expired_written(soon).is_empty());
        assert!(drive(&f.reactor, f.store.writer.set_written_hold(&page, soon)).unwrap());
        assert_eq!(f.store.writer.expired_written(soon), vec![page.clone()]);
        assert!(
            f.store
                .writer
                .expired_written(soon - Duration::from_secs(1))
                .is_empty()
        );
        let missing = f.copy(9, 1);
        assert!(
            !drive(
                &f.reactor,
                f.store.writer.set_written_hold(&id(&missing), soon)
            )
            .unwrap()
        );
        let f = f.restart(&env);
        open(&f);
        recover(&f, &env, LAYOUT, COMPACT);
        assert_eq!(f.store.writer.written(&page).unwrap().hold_until, soon);
    }

    #[test]
    fn written_segments_are_never_evicted_while_live() {
        let (_simulation, env) = sim();
        let f = opened(&env);
        recover(&f, &env, LAYOUT, COMPACT);
        let index = f.store.writer.index();
        index.set_page_capacity(64).unwrap();
        let written = f.copy(1, 100);
        let page = id(&written);
        let entry = persist(&f, &env, written).unwrap();
        // Fill the cache tail far past the slab: eviction must turn over
        // cache segments only.
        let request = scope(&env);
        for number in 2..=8 {
            f.enqueue(f.copy(number, 15 << 20)).unwrap();
            drive(&f.reactor, f.store.writer.progress(8, &request)).unwrap();
        }
        f.store.eviction.reclaim_now().ok();
        assert_eq!(read(&f, &env, &page), Some(vec![1; 116]));
        assert_eq!(
            f.segments.state(entry.location.segment).unwrap(),
            SegmentState::Sealed
        );
        assert!(!index.can_evict(entry.location.segment));
    }

    #[test]
    fn dirty_cap_refuses_the_write_that_would_exceed_it() {
        let (_simulation, env) = sim();
        let f = opened(&env);
        recover(&f, &env, LAYOUT, COMPACT);
        f.store.writer.index().set_page_capacity(64).unwrap();
        let cache = CacheId(crate::test_support::security::CACHE.into());
        let limit = f.store.writer.dirty_limit(&cache);
        assert_eq!(limit, 64 * 1024 * 1024 * 30 / 100);
        let mut number = 1;
        let refused = loop {
            let before = f.store.writer.dirty_bytes(&cache);
            match persist(&f, &env, f.copy(number, 1 << 20)) {
                Ok(entry) => {
                    assert!(before + entry.disk_bytes <= limit);
                    number += 1;
                }
                Err(error) => break (error, before),
            }
        };
        assert_eq!(refused.0, Error::Overloaded);
        let record = f.store.writer.written_pages()[0].1.disk_bytes;
        assert!(refused.1 + record > limit);
        assert!(refused.1 <= limit);
        // Releasing makes room again.
        let first = f.store.writer.written_pages()[0].0.clone();
        drive(&f.reactor, f.store.writer.release_written(&first)).unwrap();
        persist(&f, &env, f.copy(number, 1 << 20)).unwrap();
    }

    #[test]
    fn concurrent_writes_cannot_overshoot_the_dirty_cap() {
        let (_simulation, env) = sim();
        let f = opened(&env);
        recover(&f, &env, LAYOUT, COMPACT);
        f.store.writer.index().set_page_capacity(64).unwrap();
        let cache = CacheId(crate::test_support::security::CACHE.into());
        let limit = f.store.writer.dirty_limit(&cache);
        let request = scope(&env);
        // Far more concurrent stores than the cap admits.
        let copies: Vec<_> = (1..=40).map(|n| f.copy(n, 1 << 20)).collect();
        let writes = futures::future::join_all(copies.into_iter().map(|copy| {
            f.store
                .writer
                .persist_written(copy, SessionId([1; 16]), hold(), &request)
        }));
        let results = drive(&f.reactor, async { Ok(writes.await) }).unwrap();
        assert!(results.iter().any(Result::is_ok));
        assert!(
            results
                .iter()
                .filter_map(|r| r.as_ref().err())
                .all(|e| *e == Error::Overloaded)
        );
        assert!(results.iter().any(|r| r.is_err()), "cap never applied");
        assert!(f.store.writer.dirty_bytes(&cache) <= limit);
        assert_eq!(f.store.writer.writes.reserved(&cache), 0);
    }

    #[test]
    fn concurrent_writes_share_one_group_commit() {
        let (_simulation, env) = sim();
        let f = opened(&env);
        recover(&f, &env, LAYOUT, COMPACT);
        let request = scope(&env);
        let copies: Vec<_> = (1..=6).map(|n| f.copy(n, 100)).collect();
        let writes = futures::future::join_all(copies.into_iter().map(|copy| {
            f.store
                .writer
                .persist_written(copy, SessionId([1; 16]), hold(), &request)
        }));
        let results = drive(&f.reactor, async { Ok(writes.await) }).unwrap();
        assert!(results.iter().all(Result::is_ok));
        let barriers = f.store.writer.write_journal().unwrap().barriers();
        assert!(barriers < 6, "{barriers} barriers for 6 writes");
        assert_eq!(f.store.writer.written_pages().len(), 6);
    }

    #[test]
    fn compaction_keeps_only_live_state_and_round_trips() {
        let (simulation, env) = sim();
        let f = opened(&env);
        // Compact after every commit.
        recover(&f, &env, LAYOUT, 1);
        let copies: Vec<_> = (1..=4).map(|n| f.copy(n, 100)).collect();
        let ids: Vec<_> = copies.iter().map(id).collect();
        for copy in copies {
            persist(&f, &env, copy).unwrap();
        }
        drive(&f.reactor, f.store.writer.release_written(&ids[0])).unwrap();
        drive(&f.reactor, f.store.writer.drop_written(&ids[1])).unwrap();
        let journal = f.store.writer.write_journal().unwrap();
        let path = f
            ._directory
            .0
            .join(crate::store::journal::DIRECTORY)
            .join(crate::store::journal::file_name(0));
        let bytes = simulation.read_file(&path).unwrap();
        let folded = journal.fold_file(&bytes);
        assert_eq!(folded.state.pages.len(), 2);
        assert!(folded.state.sequence > 1);
        // Exactly a checkpoint and the two live pages remain.
        let (records, _) =
            racer_core::write::journal::replay(&bytes[racer_core::write::journal::HEADER_BYTES..]);
        assert_eq!(records.len(), 3);
        drop(journal);
        let f = f.restart_after(&env, || simulation.disk().crash().unwrap());
        open(&f);
        let mut restored = recover(&f, &env, LAYOUT, 1).restored;
        restored.sort_by_key(|page| page.version.object.key.0);
        assert_eq!(restored, ids[2..].to_vec());
    }

    /// Rekey evacuation moves a current-key record off its segment: the pin
    /// moves, the session and hold stay, a stale source is a no-op, and the
    /// journal replays the new location.
    #[test]
    fn relocate_moves_a_written_record_and_its_pin() {
        let (simulation, env) = sim();
        let f = opened(&env);
        recover(&f, &env, LAYOUT, COMPACT);
        let copy = f.copy(1, 100);
        let page = id(&copy);
        let before = persist(&f, &env, copy.clone()).unwrap();
        let relocate = |from| {
            drive(
                &f.reactor,
                f.store
                    .writer
                    .relocate_written(copy.clone(), from, &scope(&env)),
            )
        };
        let after = relocate(before.location.clone()).unwrap().unwrap();
        assert_ne!(after.location, before.location);
        assert_eq!(after.session, before.session);
        assert_eq!(after.hold_until, before.hold_until);
        assert_eq!(f.store.writer.written(&page), Some(after.clone()));
        let index = f.store.writer.index();
        assert_eq!(
            index.lookup(&page).unwrap().unwrap().location,
            after.location
        );
        assert_eq!(index.segment_pins(after.location.segment), 1);
        assert_eq!(f.store.writer.pinned_segments(), 1);
        // Already moved: nothing to do.
        assert_eq!(relocate(before.location.clone()).unwrap(), None);
        assert_eq!(f.store.writer.written(&page), Some(after.clone()));
        let f = f.restart_after(&env, || simulation.disk().crash().unwrap());
        open(&f);
        let recovered = recover(&f, &env, LAYOUT, COMPACT);
        assert!(recovered.lost.is_empty(), "{:?}", recovered.lost);
        assert_eq!(
            f.store.writer.written(&page).unwrap().location,
            after.location
        );
        assert_eq!(read(&f, &env, &page), Some(vec![1; 116]));
    }

    /// A checkpoint fills the page index with cache mappings; a page written
    /// after it must still be indexed on restart, evicting disposable cache
    /// mappings rather than leaving the journaled page unreadable.
    #[test]
    fn restored_written_page_evicts_checkpoint_mappings_from_a_full_index() {
        let (simulation, env) = sim();
        let f = opened(&env);
        recover(&f, &env, LAYOUT, COMPACT);
        // Room for the write too, so it does not recycle a cache segment.
        f.store.writer.index().set_page_capacity(5).unwrap();
        let request = scope(&env);
        for number in 2..=5 {
            f.enqueue(f.copy(number, 100)).unwrap();
            drive(&f.reactor, f.store.writer.progress(8, &request)).unwrap();
        }
        assert_eq!(f.store.writer.index().page_count(), 4);
        let image = drive(&f.reactor, f.store.checkpoint.snapshot_shard()).unwrap();
        f.store.checkpoint.finish_snapshot();
        let copy = f.copy(1, 100);
        let page = id(&copy);
        let entry = persist(&f, &env, copy).unwrap();
        assert_eq!(f.store.writer.index().page_count(), 5);
        let f = f.restart_after(&env, || simulation.disk().crash().unwrap());
        open(&f);
        // The restarted node indexes fewer pages: the cut alone fills it.
        f.store.writer.index().set_page_capacity(4).unwrap();
        drive(&f.reactor, f.store.recovery.install_shard(Some(image))).unwrap();
        assert_eq!(f.store.writer.index().page_count(), 4);
        let recovered = recover(&f, &env, LAYOUT, COMPACT);
        assert!(recovered.lost.is_empty(), "{:?}", recovered.lost);
        assert!(recovered.unindexed.is_empty());
        assert_eq!(recovered.restored, vec![page.clone()]);
        assert_eq!(read(&f, &env, &page), Some(vec![1; 116]));
        let index = f.store.writer.index();
        assert!(index.page_count() <= 4);
        assert_eq!(index.segment_pins(entry.location.segment), 1);
    }

    /// Checkpoint, recycle a segment, write a page into its new generation,
    /// and crash before the next checkpoint. The checkpoint restores the
    /// segment at its older generation; the journal record supersedes it,
    /// the stale checkpoint mapping is dropped, and the page survives.
    #[test]
    fn journal_supersedes_a_segment_recycled_after_the_checkpoint() {
        let (simulation, env) = sim();
        let f = opened(&env);
        recover(&f, &env, LAYOUT, COMPACT);
        let first = f.copy(1, 100);
        let old_page = id(&first);
        let old = persist(&f, &env, first).unwrap();
        let segment = old.location.segment;
        assert!(drive(&f.reactor, f.store.writer.release_written(&old_page)).unwrap());
        // The cut holds the segment at the old generation with `old_page`.
        let image = drive(&f.reactor, f.store.checkpoint.snapshot_shard()).unwrap();
        f.store.checkpoint.finish_snapshot();
        let index = f.store.writer.index();
        let mapped = index.lookup(&old_page).unwrap().unwrap().location;
        index.forget_stale(&old_page, &mapped);
        f.segments.seal_open();
        f.segments.begin_evict(segment).unwrap();
        f.segments.recycle(segment).unwrap();
        let copy = f.copy(2, 100);
        let page = id(&copy);
        let entry = persist(&f, &env, copy).unwrap();
        assert_eq!(entry.location.segment, segment);
        assert!(entry.location.generation.0 > old.location.generation.0);
        let f = f.restart_after(&env, || simulation.disk().crash().unwrap());
        open(&f);
        drive(&f.reactor, f.store.recovery.install_shard(Some(image))).unwrap();
        let index = f.store.writer.index();
        assert!(index.lookup(&old_page).unwrap().is_some());
        let recovered = recover(&f, &env, LAYOUT, COMPACT);
        assert!(recovered.lost.is_empty(), "{:?}", recovered.lost);
        assert_eq!(recovered.restored, vec![page.clone()]);
        assert_eq!(read(&f, &env, &page), Some(vec![2; 116]));
        assert_eq!(
            f.store.writer.written(&page).unwrap().location,
            entry.location
        );
        assert!(index.lookup(&old_page).unwrap().is_none());
        assert_eq!(index.segment_pins(segment), 1);
    }

    #[test]
    fn checkpointed_restart_restores_written_pages_through_the_journal() {
        let (_simulation, env) = sim();
        let f = opened(&env);
        recover(&f, &env, LAYOUT, COMPACT);
        // Checkpoint before the write: the written segment is free in the cut.
        let image = drive(&f.reactor, f.store.checkpoint.snapshot_shard()).unwrap();
        f.store.checkpoint.finish_snapshot();
        let copy = f.copy(1, 100);
        let page = id(&copy);
        let entry = persist(&f, &env, copy).unwrap();
        let f = f.restart(&env);
        open(&f);
        drive(&f.reactor, f.store.recovery.install_shard(Some(image))).unwrap();
        let recovered = recover(&f, &env, LAYOUT, COMPACT);
        assert_eq!(recovered.restored, vec![page.clone()]);
        assert_eq!(read(&f, &env, &page), Some(vec![1; 116]));
        assert_eq!(
            f.store.writer.index().segment_pins(entry.location.segment),
            1
        );
    }
}
