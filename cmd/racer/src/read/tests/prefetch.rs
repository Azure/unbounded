//! Prefetch tickets end to end on one node: the client handler, the dispatch
//! pump, the owner fill through the flight table, and normal persistence.
use super::fill::*;
use super::hot_reads::{coordinator, local_membership};
use crate::prefetch::service::{Response, handle};
use crate::test_support::security::network;
use racer_wire::control::CacheMode;
use racer_wire::object::prefetch::{PrefetchRequest, StatusQuery};

fn status_code(response: &Response) -> u16 {
    match response.head.start {
        http1::StartLine::Response { status } => status,
        _ => panic!("response expected"),
    }
}

fn json(response: &Response) -> serde_json::Value {
    serde_json::from_slice(&response.body).unwrap()
}

fn run(
    f: &mut Fixture,
    endpoint: &mut crate::read::dispatch::WorkerEndpoint,
    local: &crate::read::Coordinator,
    request: PrefetchRequest<'_>,
    body: &[u8],
) -> Response {
    let cache = f.context.object.cache.clone();
    let scope = f.scope.clone();
    let mut cx = Context::from_waker(futures::task::noop_waker_ref());
    let mut future = Box::pin(handle(local, &cache, request, body, &scope));
    for _ in 0..20_000 {
        if let Poll::Ready(response) = future.as_mut().poll(&mut cx) {
            return response;
        }
        pump_worker(endpoint, &mut f.engine, &f.crypto, &f.reactor);
    }
    panic!("prefetch request did not complete");
}

fn put_body(f: &Fixture) -> String {
    format!(
        r#"{{"refs":[{{"key":"{}","etag":{}}}]}}"#,
        f.context.object.key.to_hex(),
        serde_json::to_string(f.page.version.etag.as_str()).unwrap()
    )
}

fn get(id: &str) -> PrefetchRequest<'static> {
    PrefetchRequest::Get {
        id: id.into(),
        query: StatusQuery::default(),
    }
}

#[test]
#[allow(clippy::disallowed_methods)] // Real disk writes need wall time.
fn put_fills_every_page_through_the_owner_and_reports_success() {
    let env = racer_io::Env::host();
    let signers = network(&env, 1);
    let mut f = fixture_with(&env, 2 * PAGE_BYTES + 7, None);
    f.reactor.init().unwrap();
    let membership = local_membership(&signers[0]);
    let (local, mut endpoint, _publication) =
        coordinator(&env, &f, &signers[0], &membership, NoPeer::requester(&env));
    let body = put_body(&f);
    let put = |id: &str| PrefetchRequest::Put {
        id: id.into(),
        content_length: body.len() as u64,
        authorization: None,
    };
    let response = run(&mut f, &mut endpoint, &local, put("one"), body.as_bytes());
    assert_eq!(status_code(&response), 201, "{:?}", json(&response));
    let mut status = json(&response);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while std::time::Instant::now() < deadline {
        if status["settled"] == true {
            break;
        }
        pump_worker(&mut endpoint, &mut f.engine, &f.crypto, &f.reactor);
        status = json(&run(&mut f, &mut endpoint, &local, get("one"), b""));
    }
    assert_eq!(status["state"], "SUCCEEDED", "{status}");
    assert_eq!(status["refs_succeeded"], 1);
    assert_eq!(status["bytes"]["admitted"], 3 * PAGE_BYTES);
    assert_eq!(status["bytes"]["fetched_from_origin"], 3 * PAGE_BYTES);
    // Pages are persisted normally.
    let index = f.fill.dependencies.writer.index().clone();
    for number in 0..3 {
        let page = PageId {
            version: f.page.version.clone(),
            number: PageNumber(number),
        };
        assert!(index.lookup(&page).unwrap().is_some(), "page {number}");
    }
    // A second ticket for the same pages finds them resident.
    let response = run(&mut f, &mut endpoint, &local, put("two"), body.as_bytes());
    assert_eq!(status_code(&response), 201);
    let mut status = json(&response);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while std::time::Instant::now() < deadline {
        if status["settled"] == true {
            break;
        }
        pump_worker(&mut endpoint, &mut f.engine, &f.crypto, &f.reactor);
        status = json(&run(&mut f, &mut endpoint, &local, get("two"), b""));
    }
    assert_eq!(status["state"], "SUCCEEDED", "{status}");
    assert_eq!(status["bytes"]["already_resident"], 3 * PAGE_BYTES);
    // List and delete.
    let list = json(&run(
        &mut f,
        &mut endpoint,
        &local,
        PrefetchRequest::List,
        b"",
    ));
    assert_eq!(list["prefetches"].as_array().unwrap().len(), 2);
    let deleted = run(
        &mut f,
        &mut endpoint,
        &local,
        PrefetchRequest::Delete { id: "one".into() },
        b"",
    );
    assert_eq!(status_code(&deleted), 200);
    assert_eq!(json(&deleted)["state"], "CANCELLED");
    assert_eq!(json(&deleted)["reason"], "client");
    let missing = run(&mut f, &mut endpoint, &local, get("nope"), b"");
    assert_eq!(status_code(&missing), 404);
    assert_eq!(json(&missing)["code"], "not_found");
    for _ in 0..256 {
        pump_worker(&mut endpoint, &mut f.engine, &f.crypto, &f.reactor);
    }
    endpoint.uninstall().unwrap();
}

#[test]
#[allow(clippy::disallowed_methods)] // Real disk writes need wall time.
fn prefill_acknowledges_only_pinned_pages_including_existing_hits() {
    use crate::prefetch::{
        Priority,
        prefill::resolve_keys,
        registry::{Batch, UnitContext, UnitOutcome},
        service::dispatch,
    };
    let env = racer_io::Env::host();
    let signers = network(&env, 1);
    let mut f = fixture_with(&env, PAGE_BYTES + 7, None);
    f.reactor.init().unwrap();
    let membership = local_membership(&signers[0]);
    let (local, mut endpoint, publication) =
        coordinator(&env, &f, &signers[0], &membership, NoPeer::requester(&env));
    let index = f.fill.dependencies.writer.index().clone();
    // Resolve a static key on a custom origin without a native origin definition.
    f.origin.serve_metadata.set(true);
    let cache = f.context.object.cache.clone();
    let mut keys = [racer_authority::prefill::PrefillKey {
        key: f.context.object.key.to_hex(),
        metadata: Some("v1/weights".into()),
    }];
    let mut resolve = |keys: &[racer_authority::prefill::PrefillKey]| {
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        let mut future = Box::pin(resolve_keys(&local, &cache, keys));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            if let Poll::Ready(result) = future.as_mut().poll(&mut cx) {
                return result;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "key resolution timed out"
            );
            pump_worker(&mut endpoint, &mut f.engine, &f.crypto, &f.reactor);
        }
    };
    let (identity, metadata) = resolve(&keys).unwrap().pop().unwrap();
    assert_eq!(identity, keys[0].metadata);
    assert_eq!(metadata, f.origin.metadata.immutable());
    keys[0].metadata = Some("invalid\nheader".into());
    assert!(resolve(&keys).is_err());
    f.origin.serve_metadata.set(false);
    for (uid, sequence) in [("first", 1), ("second", 2)] {
        let batch = Batch {
            dispatcher: (f.context.object.cache.clone(), uid.into()),
            priority: Priority::Normal,
            metadata: metadata.clone(),
            context: std::sync::Arc::new(UnitContext {
                metadata: identity.clone(),
                authorization: None,
            }),
            pages: vec![0, 1],
        };
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        let pin = crate::peer::protocol::PrefillPin {
            uid: uid.into(),
            sequence,
            resident_only: false,
        };
        let mut future = Box::pin(dispatch(&local, batch, Some(pin)));
        if sequence == 1 {
            // Advance the publication while the disk fill is in flight. Its
            // acknowledgment still belongs to the route that started it.
            assert!(future.as_mut().poll(&mut cx).is_pending());
            let rerouted = crate::topology::Membership::validate(
                racer_wire::control::MembershipVersion(membership.version.0 + 10),
                membership.members().to_vec(),
            )
            .unwrap();
            let mut next =
                crate::control::Snapshot::membership_fixture(std::sync::Arc::new(rerouted));
            next.caches = publication.current().unwrap().unwrap().caches.clone();
            next.sequence.0 = 2;
            publication
                .publish(
                    std::sync::Arc::new(next),
                    env.ctx.clock.now(),
                    |_, _| Ok::<_, Error>(()),
                    || (),
                )
                .unwrap();
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let results = loop {
            if let Poll::Ready(results) = future.as_mut().poll(&mut cx) {
                break results;
            }
            assert!(std::time::Instant::now() < deadline, "owner fill timed out");
            pump_worker(&mut endpoint, &mut f.engine, &f.crypto, &f.reactor);
        };
        assert_eq!(results.len(), 2);
        index.retain_pins(|id| (id == uid).then_some(sequence));
        for (key, outcome, _) in results {
            assert_eq!(
                outcome,
                if uid == "first" {
                    UnitOutcome::Admitted
                } else {
                    UnitOutcome::Resident
                }
            );
            let page = PageId {
                version: key.version,
                number: PageNumber(key.page),
            };
            let segment = index.lookup(&page).unwrap().unwrap().location.segment;
            assert!(!index.can_evict(segment));
        }
        index.retain_pins(|_| Some(2));
        let segment = index.lookup(&f.page).unwrap().unwrap().location.segment;
        assert_eq!(index.can_evict(segment), sequence == 1);
    }
    endpoint.uninstall().unwrap();
}

#[test]
fn prefill_handoff_frees_a_full_owner_before_global_ready() {
    use crate::peer::forwarding::Forwarding;
    use crate::peer::protocol::PrefetchAction;
    use crate::prefetch::prefill::handoff_page;
    use crate::store::page_table::{IndexedPage, RecordLocation};
    use page_alloc::{Extent, Generation, SegmentId};

    const UID: &str = "11111111-1111-4111-8111-111111111111";
    let env = racer_io::Env::host();
    let signers = network(&env, 3);
    let mut f = fixture_with(&env, 64 * PAGE_BYTES, None);
    let old = pooled_membership(&mut f, &signers, &[0, 1]);
    let new = pooled_membership(&mut f, &signers, &[1, 2]);
    let moved = |from: usize, to: usize| {
        let number = (0..64)
            .map(PageNumber)
            .find(|&n| {
                let owner =
                    |pool| Placement::new(64).rank(pool, &f.context.object, n).ordered[0].clone();
                &owner(old.clone()) == signers[from].node()
                    && &owner(new.clone()) == signers[to].node()
            })
            .unwrap();
        PageId {
            number,
            version: f.page.version.clone(),
        }
    };
    let x = moved(0, 1);
    let y = moved(1, 2);
    let resident = Rc::new(Cell::new(false));
    let state = Rc::new((
        Forwarding::new(signers[1].clone()),
        Forwarding::new(signers[2].clone()),
        y.clone(),
        resident.clone(),
    ));
    let peers = Requester::scripted(
        env.ctx.clock.clone(),
        state,
        |(b, c, y, resident), request, _, _| {
            Box::pin(async move {
                let PeerOperation::Prefetch {
                    version,
                    action:
                        PrefetchAction::Fill {
                            pin: Some(pin),
                            pages,
                            ..
                        },
                } = &request.operation
                else {
                    panic!("expected a pinned fill")
                };
                assert_eq!(version, &y.version);
                assert_eq!(pages, &[y.number.0]);
                assert_eq!((pin.uid.as_str(), pin.sequence), (UID, 1));
                assert!(pin.resident_only);
                if !resident.get() {
                    return Err(Error::Unavailable);
                }
                let (signed, binding) = b.authenticate_request(request)?;
                let verified = c.verify_request(signed)?;
                let response =
                    PeerResponse::Prefetch(vec![racer_core::prefetch::PageResult::Resident]);
                b.verify_response(
                    c.authenticate_response(verified.binding(), response)?,
                    &binding,
                )
            })
        },
    );
    let (local, mut endpoint, _publication) = coordinator(&env, &f, &signers[1], &new, peers);
    let index = f.fill.dependencies.writer.index();
    index.set_page_capacity(1).unwrap();
    let entry = IndexedPage {
        location: RecordLocation {
            segment: SegmentId(0),
            generation: Generation(1),
            extent: Extent::new(0, 512).unwrap(),
        },
        page_size: local.page_size().unwrap(),
        metadata: f.origin.metadata.immutable(),
        key_id: crate::model::key_id_from_generation(1, 1).unwrap(),
        pins: vec![],
    };
    index.publish(y.clone(), entry.clone()).unwrap();
    assert!(index.pin(&y, UID, 0, None).unwrap());
    index.retain_pins(|_| Some(0));
    assert_eq!(index.preflight_capacity(&x), Err(Error::Overloaded));
    let probe = |still_assigned| {
        let (uid, page) = index.stale_pins(1).pop().unwrap();
        let first = Cell::new(true);
        futures::executor::block_on(handoff_page(&local, index, &page, &uid, 1, || {
            first.replace(false) || still_assigned
        }));
        index.can_evict(entry.location.segment)
    };
    assert!(!probe(true), "C is unavailable");
    resident.set(true);
    assert!(!probe(false), "assignment changed while waiting for C");
    assert!(probe(true), "C pinned y, so B can make room for x");
    index.remove_if_matches(&y, &entry.location);
    index.publish(x.clone(), entry).unwrap();
    assert!(index.pin(&x, UID, 1, None).unwrap());
    endpoint.uninstall().unwrap();
}

#[test]
fn prefill_validates_restored_pages_once_and_refills_stale_records() {
    use crate::peer::protocol::PrefillPin;
    use crate::prefetch::service::serve_fill;
    use racer_core::prefetch::{
        PageResult::{Admitted, Resident},
        Priority,
    };

    let env = racer_io::Env::host();
    let signers = network(&env, 1);
    let mut f = fixture_with(&env, 3 * PAGE_BYTES, None);
    f.reactor.init().unwrap();
    let membership = local_membership(&signers[0]);
    let (local, mut endpoint, _publication) =
        coordinator(&env, &f, &signers[0], &membership, NoPeer::requester(&env));
    let index = f.fill.dependencies.writer.index().clone();
    let metadata = f.origin.metadata.immutable();
    let pin = PrefillPin {
        uid: "job".into(),
        sequence: 1,
        resident_only: false,
    };
    let mut prefill = |pages: &[u64]| {
        let mut future = Box::pin(serve_fill(
            &local,
            Some(&pin),
            &f.page.version,
            pages,
            &metadata,
            Priority::Normal,
            membership.clone(),
            &f.context,
            &f.scope,
        ));
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        loop {
            if let Poll::Ready(results) = future.as_mut().poll(&mut cx) {
                break results;
            }
            f.scope.check().unwrap();
            pump_worker(&mut endpoint, &mut f.engine, &f.crypto, &f.reactor);
        }
    };
    assert_eq!(prefill(&[0, 1]), [Admitted, Admitted]);
    // The checkpoint still pins both records, but page 2's extent holds page 0.
    let mut image = index.snapshot().unwrap();
    let stale = image
        .entries
        .iter_mut()
        .find(|(page, _)| page.number.0 == 0)
        .unwrap();
    stale.0.number = PageNumber(2);
    index.restore(image).unwrap();
    f.fill.dependencies.memory.evict_idle(usize::MAX).unwrap();
    assert_eq!(prefill(&[1, 2]), [Resident, Admitted]);
    assert_eq!(prefill(&[1, 2]), [Resident, Resident]);
    assert_eq!(local.fill.metrics.count(Event::DiskHit), 1);
    assert_eq!(f.origin.calls.get(), 3);
    for (_, entry) in index.snapshot().unwrap().entries {
        assert_eq!(entry.pins, [(pin.uid.clone(), pin.sequence)]);
    }
    endpoint.uninstall().unwrap();
}

#[test]
fn put_to_a_passthrough_cache_is_409_passthrough() {
    let env = racer_io::Env::host();
    for mode in [CacheMode::PassthroughPeers, CacheMode::PassthroughLocal] {
        let signers = network(&env, 1);
        let mut f = fixture_with(&env, PAGE_BYTES + 7, None);
        f.reactor.init().unwrap();
        f.set_mode(&env, mode);
        let membership = local_membership(&signers[0]);
        let (local, mut endpoint, _publication) =
            coordinator(&env, &f, &signers[0], &membership, NoPeer::requester(&env));
        let body = put_body(&f);
        let response = run(
            &mut f,
            &mut endpoint,
            &local,
            PrefetchRequest::Put {
                id: "t".into(),
                content_length: body.len() as u64,
                authorization: None,
            },
            body.as_bytes(),
        );
        assert_eq!(status_code(&response), 409, "{mode:?}");
        assert_eq!(json(&response)["code"], "passthrough");
        endpoint.uninstall().unwrap();
    }
}

#[test]
fn bad_bodies_and_draining_nodes_get_json_errors() {
    let env = racer_io::Env::host();
    let signers = network(&env, 1);
    let mut f = fixture_with(&env, PAGE_BYTES + 7, None);
    f.reactor.init().unwrap();
    let membership = local_membership(&signers[0]);
    let (local, mut endpoint, _publication) =
        coordinator(&env, &f, &signers[0], &membership, NoPeer::requester(&env));
    let response = run(
        &mut f,
        &mut endpoint,
        &local,
        PrefetchRequest::Put {
            id: "t".into(),
            content_length: 2,
            authorization: None,
        },
        b"{}",
    );
    assert_eq!(status_code(&response), 400);
    assert_eq!(json(&response)["code"], "invalid_request");
    local.prefetch_directory().prefetch.stop();
    let response = run(&mut f, &mut endpoint, &local, PrefetchRequest::List, b"");
    assert_eq!(status_code(&response), 503);
    assert_eq!(json(&response)["code"], "unavailable");
    endpoint.uninstall().unwrap();
}

/// Two members where the fixture cache's selector pool holds only `pool`.
/// Publishes the same pools from `f`.
fn pooled_membership(
    f: &mut Fixture,
    signers: &[Rc<crate::peer::protocol::Signatures>],
    pool: &[usize],
) -> std::sync::Arc<crate::topology::Membership> {
    use crate::topology::Member;
    use racer_wire::control::{MembershipVersion, Pool, PoolId};
    let mut nodes: Vec<_> = signers.iter().map(|s| s.node().clone()).collect();
    nodes.sort();
    let members = nodes
        .iter()
        .map(|node| Member {
            node: node.clone(),
            shares: std::num::NonZeroU32::new(1).unwrap(),
            peer_endpoint: "127.0.0.1:8000".into(),
            rails: vec![],
            site: String::new(),
        })
        .collect();
    let mut selected: Vec<u32> = pool
        .iter()
        .map(|&i| nodes.iter().position(|n| n == signers[i].node()).unwrap() as u32)
        .collect();
    selected.sort();
    let pools = vec![Pool {
        id: PoolId("sel-0123456789abcdef0123456789abcdef".into()),
        rank: 1 << 32,
        members: Some(selected),
        caches: vec![f.context.object.cache.clone()],
    }];
    f.pools = Some(pools.clone());
    std::sync::Arc::new(
        crate::topology::Membership::validate_with_pools(
            MembershipVersion(1),
            members,
            pools,
            None,
        )
        .unwrap(),
    )
}

/// A lagging sender that still carries a retained membership in which this
/// node was a pool member is refused once the current membership moved this
/// node out of the cache's pool.
#[test]
fn a_node_that_left_the_cache_pool_refuses_retained_membership_requests() {
    let env = racer_io::Env::host();
    let signers = network(&env, 2);
    let mut f = fixture_with(&env, PAGE_BYTES + 7, None);
    f.reactor.init().unwrap();
    let retained = pooled_membership(&mut f, &signers, &[0]);
    let current = pooled_membership(&mut f, &signers, &[1]);
    assert!(retained.serves(&f.context.object.cache, signers[0].node()));
    let (local, mut endpoint, _publication) =
        coordinator(&env, &f, &signers[0], &current, NoPeer::requester(&env));
    let context = crate::security::OriginContext {
        object: f.context.object.clone(),
        metadata: None,
        authorization: None,
    };
    for action in [
        crate::peer::protocol::PrefetchAction::Probe { pages: vec![0] },
        crate::peer::protocol::PrefetchAction::Fill {
            pin: None,
            page_size: crate::model::PageSize::DEFAULT,
            pages: vec![0],
            length: PAGE_BYTES + 7,
            content_type: None,
            priority: racer_core::prefetch::Priority::default(),
        },
    ] {
        let response = futures::executor::block_on(crate::prefetch::service::serve(
            &local,
            f.page.version.clone(),
            action,
            retained.clone(),
            &context,
            &f.scope,
        ))
        .unwrap();
        assert!(matches!(response, PeerResponse::StaleMembership));
    }
    endpoint.uninstall().unwrap();
}

/// An owner refuses a fill whose pages were cut at another page size
/// than the cluster's, before probing or filling anything.
#[test]
fn owner_refuses_a_fill_cut_at_another_page_size() {
    let env = racer_io::Env::host();
    let signers = network(&env, 2);
    let mut f = fixture_with(&env, PAGE_BYTES + 7, None);
    f.reactor.init().unwrap();
    let membership = pooled_membership(&mut f, &signers, &[0]);
    let (local, mut endpoint, _publication) =
        coordinator(&env, &f, &signers[0], &membership, NoPeer::requester(&env));
    assert_eq!(local.page_size(), Ok(crate::model::PageSize::DEFAULT));
    let context = crate::security::OriginContext {
        object: f.context.object.clone(),
        metadata: None,
        authorization: None,
    };
    let result = futures::executor::block_on(crate::prefetch::service::serve(
        &local,
        f.page.version.clone(),
        crate::peer::protocol::PrefetchAction::Fill {
            pin: None,
            page_size: crate::model::PageSize::new(64 << 10).unwrap(),
            pages: vec![0],
            length: PAGE_BYTES + 7,
            content_type: None,
            priority: racer_core::prefetch::Priority::default(),
        },
        membership.clone(),
        &context,
        &f.scope,
    ));
    assert!(matches!(result, Err(Error::InvalidRequest)));
    endpoint.uninstall().unwrap();
}

/// Pages are placed only over the cache's pool. With this node the only
/// pool member, it owns every page, so no peer is asked.
#[test]
#[allow(clippy::disallowed_methods)] // Real disk writes need wall time.
fn put_ranks_owners_only_within_the_cache_pool() {
    let env = racer_io::Env::host();
    let signers = network(&env, 2);
    let mut f = fixture_with(&env, 4 * PAGE_BYTES + 7, None);
    f.reactor.init().unwrap();
    let membership = pooled_membership(&mut f, &signers, &[0]);
    let (local, mut endpoint, _publication) =
        coordinator(&env, &f, &signers[0], &membership, NoPeer::requester(&env));
    let body = put_body(&f);
    let put = PrefetchRequest::Put {
        id: "t".into(),
        content_length: body.len() as u64,
        authorization: None,
    };
    let response = run(&mut f, &mut endpoint, &local, put, body.as_bytes());
    assert_eq!(status_code(&response), 201, "{:?}", json(&response));
    let mut status = json(&response);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while std::time::Instant::now() < deadline && status["settled"] != true {
        pump_worker(&mut endpoint, &mut f.engine, &f.crypto, &f.reactor);
        status = json(&run(&mut f, &mut endpoint, &local, get("t"), b""));
    }
    assert_eq!(status["state"], "SUCCEEDED", "{status}");
    assert_eq!(status["bytes"]["fetched_from_origin"], 5 * PAGE_BYTES);
    for _ in 0..256 {
        pump_worker(&mut endpoint, &mut f.engine, &f.crypto, &f.reactor);
    }
    endpoint.uninstall().unwrap();
}

/// A node outside the cache's pool neither accepts tickets nor fills pages
/// for peers: a peer that ranked it as owner used a stale membership.
#[test]
fn a_node_outside_the_cache_pool_refuses_tickets_and_fills() {
    let env = racer_io::Env::host();
    let signers = network(&env, 2);
    let mut f = fixture_with(&env, PAGE_BYTES + 7, None);
    f.reactor.init().unwrap();
    let membership = pooled_membership(&mut f, &signers, &[1]);
    let (local, mut endpoint, _publication) =
        coordinator(&env, &f, &signers[0], &membership, NoPeer::requester(&env));
    let body = put_body(&f);
    let put = PrefetchRequest::Put {
        id: "t".into(),
        content_length: body.len() as u64,
        authorization: None,
    };
    let response = run(&mut f, &mut endpoint, &local, put, body.as_bytes());
    assert_eq!(status_code(&response), 503);
    assert_eq!(json(&response)["code"], "unavailable");
    let context = crate::security::OriginContext {
        object: f.context.object.clone(),
        metadata: None,
        authorization: None,
    };
    for action in [
        crate::peer::protocol::PrefetchAction::Probe { pages: vec![0] },
        crate::peer::protocol::PrefetchAction::Fill {
            pin: None,
            page_size: crate::model::PageSize::DEFAULT,
            pages: vec![0],
            length: PAGE_BYTES + 7,
            content_type: None,
            priority: racer_core::prefetch::Priority::default(),
        },
    ] {
        let response = futures::executor::block_on(crate::prefetch::service::serve(
            &local,
            f.page.version.clone(),
            action,
            membership.clone(),
            &context,
            &f.scope,
        ))
        .unwrap();
        assert!(matches!(response, PeerResponse::StaleMembership));
    }
    endpoint.uninstall().unwrap();
}
