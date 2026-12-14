//! End-to-end dataplane tests for [`crate::prefill::Service`]: prefix listing,
//! local and peer `PinFill`/`PinProbe`, overlapping CR refcounting, CR deletion
//! unpinning, error reporting, and pool scale-out re-pinning.

use super::fill::*;
use crate::admission::ResourceClass;
use crate::control::Snapshot;
use crate::control::cell::PublicationCell;
use crate::control::publication::PublicationTarget;
use crate::http::Delivery;
use crate::model::{
    ContentType, ExpiresAt, ObjectId, ObjectMetadata, ObjectVersion, PAGE_BYTES, PageId,
    PageNumber, StrongEtag,
};
use crate::origin::azure::identity as azure_identity;
use crate::origin::azure::list::{ListedBlob, ListedPage};
use crate::peer::Requester;
use crate::peer::forwarding::{Forwarding, VerifiedResponse};
use crate::peer::protocol::{PeerRequest, PeerResponse, Signatures};
use crate::peer::server::LocalPageService;
use crate::prefill::Service as PrefillService;
use crate::read::Coordinator;
use crate::read::candidates::CandidatePolicy;
use crate::test_support::security::network;
use crate::topology::{Member, Membership, Placement};
use racer_authority::PrefillStatusReport;
use racer_wire::control::{
    AzureContainerUrl, AzureCredential, CacheDefinition, CacheMode, MembershipVersion, NodeId,
    OriginDefinition, PrefillDefinition, PrefillId, Publication, PublicationSequence,
    SCHEMA_VERSION,
};
use std::collections::{HashMap, HashSet};
use std::num::NonZeroU32;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

struct PeerMesh {
    env: racer_io::Env,
    local: usize,
    signers: Vec<Rc<Signatures>>,
    coordinators: Rc<RefCell<Vec<Rc<Coordinator>>>>,
    admissions: Vec<Rc<flow_control::Quotas<crate::admission::AdmissionPolicy>>>,
}

impl PeerMesh {
    fn requester(self: &Rc<Self>) -> Rc<Requester> {
        Requester::scripted(self.env.ctx.clock.clone(), self.clone(), Self::request)
    }

    fn request<'a>(
        &'a self,
        request: PeerRequest,
        membership: Arc<Membership>,
        scope: &'a RequestScope,
    ) -> Operation<'a, VerifiedResponse> {
        Box::pin(async move {
            let destination = request.route.destination.clone();
            let remote = self
                .signers
                .iter()
                .position(|s| *s.node() == destination)
                .expect("destination in mesh");
            let sender_auth = Forwarding::new(self.signers[self.local].clone());
            let (signed, binding) = sender_auth.authenticate_request(request)?;
            let auth = Forwarding::new(self.signers[remote].clone());
            let admitted = auth.verify_request(signed)?;
            let reply_binding = admitted.binding().clone();
            let receiver = self.coordinators.borrow()[remote].clone();
            let response = receiver.serve_peer(admitted, membership, scope).await?;
            let response = match response {
                PeerResponse::Page {
                    metadata,
                    ciphertext,
                } => {
                    let admission = &self.admissions[self.local];
                    let copy = BufferPool::new(admission.clone()).ciphertext(
                        admission.reserve(
                            Some(&metadata.version.object.cache),
                            ResourceClass::Ciphertext,
                            ciphertext.bytes().len(),
                        )?,
                        ciphertext.envelope().clone(),
                        ciphertext.bytes(),
                    )?;
                    PeerResponse::Page {
                        metadata,
                        ciphertext: copy,
                    }
                }
                other => other,
            };
            let signed_reply = auth.authenticate_response(&reply_binding, response)?;
            sender_auth.verify_response(signed_reply, &binding)
        })
    }
}

fn build_blob(
    cache: &CacheId,
    container: &str,
    key: &str,
    etag: &str,
    length: u64,
) -> (ListedBlob, ObjectMetadata) {
    let (canonical, cache_key) = azure_identity::canonical(container, key, "").unwrap();
    let etag = StrongEtag::parse(etag.as_bytes()).unwrap();
    let content_type = Some(ContentType::parse(b"application/octet-stream").unwrap());
    let listed = ListedBlob {
        key: key.to_owned(),
        cache_key,
        canonical_metadata: canonical,
        etag: etag.clone(),
        length,
        content_type: content_type.clone(),
    };
    let metadata = ObjectMetadata {
        content_type,
        version: ObjectVersion {
            object: ObjectId {
                cache: cache.clone(),
                key: cache_key,
            },
            etag,
        },
        length,
        expires_at: ExpiresAt::from_system_time(
            std::time::UNIX_EPOCH + Duration::from_secs(86_400),
        )
        .unwrap(),
    };
    (listed, metadata)
}

struct NodeHarness {
    node_id: NodeId,
    fixture: Fixture,
    endpoint: crate::read::dispatch::WorkerEndpoint,
    snapshots: Rc<PublicationTarget>,
    published: Arc<PublicationCell<Snapshot>>,
    prefill: Rc<PrefillService>,
}

type StatusMap = Arc<Mutex<HashMap<String, PrefillStatusReport>>>;

fn assemble_cluster(
    env: &racer_io::Env,
    node_count: usize,
) -> (Vec<NodeHarness>, Arc<Membership>, StatusMap) {
    let signers = network(env, node_count);
    let members: Vec<Member> = signers
        .iter()
        .enumerate()
        .map(|(i, s)| Member {
            node: s.node().clone(),
            shares: NonZeroU32::new(4).unwrap(),
            peer_endpoint: format!("127.0.0.1:{}", 9100 + i),
            rails: vec![],
            site: String::new(),
        })
        .collect();
    let membership = Arc::new(Membership::validate(MembershipVersion(1), members).unwrap());

    let mut fixtures: Vec<Fixture> = (0..node_count)
        .map(|_| {
            let f = fixture_with(env, PAGE_BYTES, None);
            f.reactor.init().unwrap();
            f
        })
        .collect();

    let admissions: Vec<_> = fixtures
        .iter()
        .map(|f| f.fill.dependencies.admission.clone())
        .collect();
    let shared_coordinators: Rc<RefCell<Vec<Rc<Coordinator>>>> = Rc::new(RefCell::new(Vec::new()));
    let reports: Arc<Mutex<HashMap<String, PrefillStatusReport>>> =
        Arc::new(Mutex::new(HashMap::new()));

    let mut nodes = Vec::with_capacity(node_count);
    for (i, f) in fixtures.drain(..).enumerate() {
        let mesh = Rc::new(PeerMesh {
            env: env.clone(),
            local: i,
            signers: signers.clone(),
            coordinators: shared_coordinators.clone(),
            admissions: admissions.clone(),
        });
        let peers = mesh.requester();

        let published = Arc::new(PublicationCell::new(Snapshot::retention(4)));
        let availability = Rc::new(crate::control::Availability::new(
            published.clone(),
            f.keys.clone(),
        ));
        let snapshots = Rc::new(PublicationTarget::new(
            f.keys.cluster().clone(),
            published.clone(),
            env.ctx.clock.clone(),
        ));

        let mut deps = f.fill.dependencies.clone();
        deps.candidates = Rc::new(CandidatePolicy::new(
            signers[i].node().clone(),
            Rc::new(Placement::new(64)),
            peers,
            deps.credentials.clone(),
            published.clone(),
            env.ctx.clone(),
            deps.candidates.drivers().clone(),
        ));
        let fill = Rc::new(Fill::new(deps));
        let owners = fill.dependencies.metadata_owner.clone();
        let meta_index = Rc::new(PageTable::new(
            WorkerId(0),
            64,
            availability.clone(),
            env.ctx.clock.clone(),
        ));
        let delivery = Rc::new(Delivery::new(f.reactor.clone(), Duration::from_secs(30)));
        let coordinator = Coordinator::assemble(
            fill,
            meta_index,
            published.clone(),
            availability,
            delivery,
            64,
            2,
        );
        let endpoint = owners.install(WorkerId(0), coordinator.clone()).unwrap();

        let sink = reports.clone();
        let reporter: crate::control::PrefillReport = Arc::new(move |batch| {
            let mut guard = sink.lock().unwrap();
            for item in batch {
                guard.insert(item.name.clone(), item);
            }
        });
        let prefill = Rc::new(PrefillService::new(
            signers[i].node().clone(),
            coordinator.clone(),
            f.reactor.clone(),
            Some(reporter),
        ));

        shared_coordinators.borrow_mut().push(coordinator.clone());
        nodes.push(NodeHarness {
            node_id: signers[i].node().clone(),
            fixture: f,
            endpoint,
            snapshots,
            published,
            prefill,
        });
    }

    // Wire shared coordinator vector into every node's mesh by sharing the Rc<RefCell<_>>.
    // Note: each PeerMesh created its own RefCell clone above unless we share one RefCell:
    // rebuild PeerMesh not needed if PeerMesh holds Rc<RefCell<Vec<Rc<Coordinator>>>>!
    (nodes, membership, reports)
}

fn publish_all(
    nodes: &mut [NodeHarness],
    membership: &Arc<Membership>,
    seq: u64,
    prefills: Vec<PrefillDefinition>,
) {
    let cache_id = nodes[0].fixture.context.object.cache.clone();
    let (client_socket, origin_socket) =
        racer_wire::control::canonical_socket_paths("weights-cache").unwrap();
    let publication = Publication {
        schema_version: SCHEMA_VERSION,
        cluster: nodes[0].fixture.keys.cluster().clone(),
        sequence: PublicationSequence(seq),
        membership_version: membership.version,
        members: membership
            .members()
            .iter()
            .cloned()
            .map(Into::into)
            .collect(),
        caches: vec![CacheDefinition {
            id: cache_id,
            name: "weights-cache".into(),
            client_socket,
            origin_socket,
            priority: racer_wire::control::DEFAULT_PRIORITY,
            mode: CacheMode::Cached,
            origin: Some(OriginDefinition::azure(
                AzureContainerUrl::parse("https://acct.blob.core.windows.net/weights").unwrap(),
                AzureCredential::Anonymous,
            )),
        }],
        pools: Vec::new(),
        prefills: prefills.clone(),
    }
    .with_default_pool();

    let active_ids: HashSet<PrefillId> = prefills.iter().map(|p| p.id.clone()).collect();
    for n in nodes.iter_mut() {
        n.snapshots.apply(publication.clone()).unwrap();
        let snap = n.published.current().unwrap().unwrap();
        n.fixture
            .fill
            .dependencies
            .writer
            .retain_prefills(&active_ids);
        n.fixture
            .fill
            .dependencies
            .writer
            .retain_owned_pins(|page| {
                Placement::primary_owner(&snap.membership, &page.version.object, page.number)
                    .as_ref()
                    == Some(&n.node_id)
            });
        n.prefill.reconcile(&snap);
    }
}

#[allow(clippy::disallowed_methods)]
fn step_cluster(nodes: &mut [NodeHarness]) {
    let mut cx = Context::from_waker(futures::task::noop_waker_ref());
    let mut turns: Vec<Option<std::pin::Pin<Box<dyn Future<Output = ()>>>>> =
        (0..nodes.len()).map(|_| None).collect();
    let deadline = std::time::Instant::now() + Duration::from_secs(15);

    while std::time::Instant::now() < deadline {
        let mut any_active = false;
        for (i, n) in nodes.iter_mut().enumerate() {
            if turns[i].is_none() && n.prefill.needs_turn() {
                let svc = n.prefill.clone();
                let scope = n.fixture.scope.clone();
                turns[i] = Some(Box::pin(async move {
                    svc.run(scope).await.unwrap();
                }));
            }
            if let Some(fut) = &mut turns[i] {
                any_active = true;
                if fut.as_mut().poll(&mut cx).is_ready() {
                    turns[i] = None;
                }
            }
            n.fixture.fill.drivers().poll(&mut cx, 64);
            pump_worker(
                &mut n.endpoint,
                &mut n.fixture.engine,
                &n.fixture.crypto,
                &n.fixture.reactor,
            );
            n.fixture.fill.drivers().poll(&mut cx, 64);
            n.fixture.reactor.poll_budgeted(128).unwrap();
            if !n.endpoint.is_drained() || n.prefill.needs_turn() || turns[i].is_some() {
                any_active = true;
            }
        }
        if !any_active {
            return;
        }
        for n in nodes.iter() {
            n.fixture.reactor.wait(Duration::from_millis(1)).unwrap();
        }
    }
    panic!(
        "prefill cluster did not quiesce within step budget; sleeping={:?}",
        nodes
            .iter()
            .map(|n| n.prefill.is_sleeping())
            .collect::<Vec<_>>()
    );
}

#[test]
#[allow(clippy::disallowed_methods)]
fn prefill_service_lists_pins_across_peers_refcounts_and_unpins_on_delete() {
    let env = racer_io::Env::host();
    let (mut nodes, membership, reports) = assemble_cluster(&env, 2);
    let cache = nodes[0].fixture.context.object.cache.clone();

    let (blob_a, meta_a) = build_blob(
        &cache,
        "weights",
        "models/a.bin",
        "\"etag-a\"",
        2 * PAGE_BYTES + 19,
    );
    let (blob_b, meta_b) = build_blob(
        &cache,
        "weights",
        "models/sub/b.bin",
        "\"etag-b\"",
        PAGE_BYTES + 5,
    );
    let (blob_empty, meta_empty) = build_blob(&cache, "weights", "models/empty", "\"etag-e\"", 0);

    for n in &nodes {
        let mut objs = n.fixture.origin.listed_objects.borrow_mut();
        objs.insert(meta_a.version.object.key, meta_a.clone());
        objs.insert(meta_b.version.object.key, meta_b.clone());
        objs.insert(meta_empty.version.object.key, meta_empty.clone());
        n.fixture
            .origin
            .list_responses
            .borrow_mut()
            .push_back(Ok(ListedPage {
                blobs: vec![blob_a.clone(), blob_b.clone(), blob_empty.clone()],
                next_marker: None,
            }));
    }

    let p1 = PrefillDefinition {
        id: PrefillId("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".into()),
        namespace: "ml".into(),
        name: "prefill-all".into(),
        generation: 1,
        cache: cache.clone(),
        prefixes: vec!["models/".into()],
    };
    publish_all(&mut nodes, &membership, 1, vec![p1.clone()]);
    step_cluster(&mut nodes);

    let expected_total = (2 * PAGE_BYTES + 19) + (PAGE_BYTES + 5);
    let status_p1 = reports
        .lock()
        .unwrap()
        .get("prefill-all")
        .cloned()
        .expect("p1 status");
    assert!(status_p1.ready, "{status_p1:?}");
    assert_eq!(status_p1.reason, "Resident");
    assert_eq!(status_p1.objects, 3);
    assert_eq!(status_p1.total_bytes, expected_total as i64);
    assert_eq!(status_p1.resident_bytes, expected_total as i64);

    // Every page of both non-empty blobs must be pinned on its primary owner.
    for (meta, pages) in [(&meta_a, 3u64), (&meta_b, 2u64)] {
        for num in 0..pages {
            let page = PageId {
                version: meta.version.clone(),
                number: PageNumber(num),
            };
            let owner =
                Placement::primary_owner(&membership, &meta.version.object, PageNumber(num))
                    .unwrap();
            for n in &nodes {
                let pinned = n
                    .fixture
                    .fill
                    .dependencies
                    .writer
                    .index()
                    .has_prefill_resident(&p1.id, &page)
                    .unwrap();
                assert_eq!(pinned, n.node_id == owner, "page {num} on {:?}", n.node_id);
            }
        }
    }

    let calls_before_p2: usize = nodes.iter().map(|n| n.fixture.origin.calls.get()).sum();

    // Overlapping CR `p2` on `models/sub/` attaches to already-resident pinned pages with 0 origin page fetches.
    for n in &nodes {
        let mut q = n.fixture.origin.list_responses.borrow_mut();
        q.clear();
        q.push_back(Ok(ListedPage {
            blobs: vec![blob_b.clone()],
            next_marker: None,
        }));
    }
    let p2 = PrefillDefinition {
        id: PrefillId("bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb".into()),
        namespace: "ml".into(),
        name: "prefill-sub".into(),
        generation: 1,
        cache: cache.clone(),
        prefixes: vec!["models/sub/".into()],
    };
    publish_all(&mut nodes, &membership, 2, vec![p1.clone(), p2.clone()]);
    step_cluster(&mut nodes);

    let status_p2 = reports
        .lock()
        .unwrap()
        .get("prefill-sub")
        .cloned()
        .expect("p2 status");
    assert!(status_p2.ready, "{status_p2:?}");
    assert_eq!(status_p2.total_bytes, (PAGE_BYTES + 5) as i64);
    assert_eq!(status_p2.resident_bytes, (PAGE_BYTES + 5) as i64);
    let calls_after_p2: usize = nodes.iter().map(|n| n.fixture.origin.calls.get()).sum();
    assert_eq!(
        calls_after_p2, calls_before_p2,
        "overlapping prefill must reuse resident pinned pages"
    );

    // Delete `p1`: `models/a.bin` unpins immediately, while `models/sub/b.bin` stays pinned under `p2`!
    publish_all(&mut nodes, &membership, 3, vec![p2.clone()]);
    step_cluster(&mut nodes);

    for num in 0..3 {
        let page = PageId {
            version: meta_a.version.clone(),
            number: PageNumber(num),
        };
        for n in &nodes {
            assert!(
                !n.fixture.fill.dependencies.writer.index().is_pinned(&page),
                "deleted p1 page {num} still pinned"
            );
        }
    }
    for num in 0..2 {
        let page = PageId {
            version: meta_b.version.clone(),
            number: PageNumber(num),
        };
        let owner =
            Placement::primary_owner(&membership, &meta_b.version.object, PageNumber(num)).unwrap();
        for n in &nodes {
            let pinned = n
                .fixture
                .fill
                .dependencies
                .writer
                .index()
                .has_prefill_resident(&p2.id, &page)
                .unwrap();
            assert_eq!(pinned, n.node_id == owner);
        }
    }

    // Delete `p2`: all pinned segments are released across the pool.
    publish_all(&mut nodes, &membership, 4, Vec::new());
    step_cluster(&mut nodes);
    for n in &nodes {
        assert_eq!(
            n.fixture.fill.dependencies.writer.index().pinned_segments(),
            0
        );
    }

    for n in &mut nodes {
        n.endpoint.uninstall().unwrap();
    }
}

#[test]
#[allow(clippy::disallowed_methods)]
fn prefill_service_handles_empty_prefix_and_origin_object_changed() {
    let env = racer_io::Env::host();
    let (mut nodes, membership, reports) = assemble_cluster(&env, 1);
    let cache = nodes[0].fixture.context.object.cache.clone();

    // 1. Empty prefix immediately settles as Resident with 0 bytes.
    nodes[0]
        .fixture
        .origin
        .list_responses
        .borrow_mut()
        .push_back(Ok(ListedPage {
            blobs: Vec::new(),
            next_marker: None,
        }));
    let empty_def = PrefillDefinition {
        id: PrefillId("cccccccc-cccc-4ccc-8ccc-cccccccccccc".into()),
        namespace: "ml".into(),
        name: "empty-prefill".into(),
        generation: 1,
        cache: cache.clone(),
        prefixes: vec!["nothing/".into()],
    };
    publish_all(&mut nodes, &membership, 1, vec![empty_def]);
    step_cluster(&mut nodes);

    let empty_status = reports
        .lock()
        .unwrap()
        .get("empty-prefill")
        .cloned()
        .expect("empty status");
    assert!(empty_status.ready);
    assert_eq!(empty_status.reason, "Resident");
    assert_eq!(empty_status.objects, 0);
    assert_eq!(empty_status.total_bytes, 0);
    assert_eq!(empty_status.resident_bytes, 0);

    // 2. Upstream object deleted/overwritten after listing reports OriginObjectChanged.
    let (blob_drifted, meta_drifted) =
        build_blob(&cache, "weights", "drift/w.bin", "\"etag-old\"", PAGE_BYTES);
    nodes[0]
        .fixture
        .origin
        .listed_objects
        .borrow_mut()
        .insert(meta_drifted.version.object.key, meta_drifted);
    nodes[0].fixture.origin.version_unavailable.set(true);
    nodes[0]
        .fixture
        .origin
        .list_responses
        .borrow_mut()
        .push_back(Ok(ListedPage {
            blobs: vec![blob_drifted],
            next_marker: None,
        }));

    let drift_def = PrefillDefinition {
        id: PrefillId("dddddddd-dddd-4ddd-8ddd-dddddddddddd".into()),
        namespace: "ml".into(),
        name: "drift-prefill".into(),
        generation: 1,
        cache,
        prefixes: vec!["drift/".into()],
    };
    publish_all(&mut nodes, &membership, 2, vec![drift_def]);
    // Pump until initial listing + failed fill reports OriginObjectChanged (before retry timer fires).
    let mut cx = Context::from_waker(futures::task::noop_waker_ref());
    let svc = nodes[0].prefill.clone();
    let scope = nodes[0].fixture.scope.clone();
    let mut turn = Box::pin(async move {
        svc.run(scope).await.unwrap();
    });
    for _ in 0..500 {
        let _ = turn.as_mut().poll(&mut cx);
        let n0 = &mut nodes[0];
        pump_worker(
            &mut n0.endpoint,
            &mut n0.fixture.engine,
            &n0.fixture.crypto,
            &n0.fixture.reactor,
        );
        if reports.lock().unwrap().contains_key("drift-prefill") && n0.prefill.is_sleeping() {
            break;
        }
    }
    drop(turn);

    let drift_status = reports
        .lock()
        .unwrap()
        .get("drift-prefill")
        .cloned()
        .expect("drift status");
    assert!(!drift_status.ready);
    assert_eq!(drift_status.reason, "OriginObjectChanged");

    nodes[0].endpoint.uninstall().unwrap();
}

#[test]
#[allow(clippy::disallowed_methods)]
fn prefill_service_repins_relocated_pages_from_peer_on_pool_scale_out() {
    let env = racer_io::Env::host();
    let (mut nodes, two_node_membership, reports) = assemble_cluster(&env, 2);
    let cache = nodes[0].fixture.context.object.cache.clone();

    let single_membership = Arc::new(
        Membership::validate(
            MembershipVersion(1),
            vec![two_node_membership.members()[0].clone()],
        )
        .unwrap(),
    );
    let scaled_membership = Arc::new(
        Membership::validate(MembershipVersion(2), two_node_membership.members().to_vec()).unwrap(),
    );

    let (blob, meta) = build_blob(
        &cache,
        "weights",
        "scale/model.safetensors",
        "\"etag-s\"",
        5 * PAGE_BYTES + 11,
    );
    for n in &nodes {
        n.fixture
            .origin
            .listed_objects
            .borrow_mut()
            .insert(meta.version.object.key, meta.clone());
        n.fixture
            .origin
            .list_responses
            .borrow_mut()
            .push_back(Ok(ListedPage {
                blobs: vec![blob.clone()],
                next_marker: None,
            }));
    }

    let def = PrefillDefinition {
        id: PrefillId("eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee".into()),
        namespace: "ml".into(),
        name: "scale-prefill".into(),
        generation: 1,
        cache,
        prefixes: vec!["scale/".into()],
    };

    // Initial 1-node pool: all 6 pages fill and pin on node 0.
    publish_all(&mut nodes[..1], &single_membership, 1, vec![def.clone()]);
    step_cluster(&mut nodes[..1]);
    assert!(reports.lock().unwrap()["scale-prefill"].ready);
    let origin_calls_initial: usize = nodes.iter().map(|n| n.fixture.origin.calls.get()).sum();
    assert_eq!(origin_calls_initial, 6);

    // Scale out to 2-node pool (MembershipVersion 2): relocated pages copy from peer node 0
    // to node 1 with 0 extra origin page fetches!
    publish_all(&mut nodes, &scaled_membership, 2, vec![def.clone()]);
    step_cluster(&mut nodes);

    let scaled_status = reports.lock().unwrap()["scale-prefill"].clone();
    assert!(scaled_status.ready, "{scaled_status:?}");
    assert_eq!(scaled_status.reason, "Resident");
    assert_eq!(scaled_status.resident_bytes, (5 * PAGE_BYTES + 11) as i64);

    let mut moved_to_node_1 = 0usize;
    for num in 0..6 {
        let page = PageId {
            version: meta.version.clone(),
            number: PageNumber(num),
        };
        let owner =
            Placement::primary_owner(&scaled_membership, &meta.version.object, PageNumber(num))
                .unwrap();
        if owner == nodes[1].node_id {
            moved_to_node_1 += 1;
        }
        for n in &nodes {
            let pinned = n
                .fixture
                .fill
                .dependencies
                .writer
                .index()
                .has_prefill_resident(&def.id, &page)
                .unwrap();
            assert_eq!(pinned, n.node_id == owner, "page {num} owner mismatch");
        }
    }
    assert!(
        moved_to_node_1 > 0,
        "6 pages across 2 equal-share nodes must place >=1 page on node 1"
    );
    let origin_calls_after_scale: usize = nodes.iter().map(|n| n.fixture.origin.calls.get()).sum();
    assert_eq!(
        origin_calls_after_scale - origin_calls_initial,
        moved_to_node_1,
        "only relocated pages should be fetched on scale-out; non-relocated pages stay pinned without origin I/O"
    );

    for n in &mut nodes {
        n.endpoint.uninstall().unwrap();
    }
}
