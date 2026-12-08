//! Targeted regressions using the same assembled multi-node harness as the corpus.
use super::*;

pub(super) fn completed_peer_dispatches_do_not_exhaust_worker_cancellation() {
    use crate::model::MetadataSelector;
    use crate::peer::protocol::FetchMode;
    use crate::peer::protocol::Operation as PeerOperation;
    use crate::peer::protocol::PeerRequest;
    use crate::peer::protocol::PeerResponse;
    use crate::security::OriginContext;
    use crate::topology::RouteBudget;
    use futures::Stream;
    use futures::stream::FuturesUnordered;

    let sim = SimOs::new();
    let clock = racer_io::SimClock::new(73);
    let env = racer_io::Env::sim(&sim, clock.ctx(0));
    let mut harness = Harness::new(73, sim, clock, false);
    harness.add(&env, None);
    harness.add(&env, None);
    let target = harness
        .nodes
        .iter()
        .position(|n| n.workers.len() == 2)
        .unwrap();
    let source = 1 - target;
    let app = &harness.nodes[target].workers[0].app;
    let mut object = ObjectId {
        cache: harness.definition(0).id,
        key: CacheKey([0; 32]),
    };
    while app.directory.metadata_owner(&object).unwrap() != WorkerId(1) {
        object.key.0[0] += 1;
    }
    let server = app.peers.clone();
    // Exactly the long-lived scope used by WorkerApplication's ingress loop.
    let worker_scope = app.task_scope.clone().unwrap();
    let membership = app.snapshots.current().unwrap().membership.clone();
    let destination = harness.nodes[target].config.node.clone();
    let sender = &harness.nodes[source].workers[0].app;
    let signatures = Rc::new(Signatures::new(
        sender.keys.clone(),
        Rc::new(Certificates::new(
            harness.nodes[source].config.cluster.clone(),
            sender.keys.clone(),
        )),
        env.ctx.clone(),
    ));
    let forwarding = Forwarding::new(signatures);
    let credentials = CredentialCrypto::new(
        sender.keys.clone(),
        sender.runtime.admission.clone(),
        env.ctx.clone().rng,
    );
    for round in 0u64..1100 {
        let scope = RequestScope::on(
            &env.ctx.clock,
            RequestId([1; 16]),
            env.ctx.now() + Duration::from_secs(5),
        )
        .unwrap();
        let mut attempt = [0; 16];
        attempt[..8].copy_from_slice(&round.to_le_bytes());
        let attempt = AttemptId(attempt);
        let context = OriginContext {
            object: object.clone(),
            metadata: None,
            authorization: None,
        };
        let request = PeerRequest {
            operation: PeerOperation::Metadata {
                object: object.clone(),
                selector: MetadataSelector::Fresh,
                mode: FetchMode::CopyOnly,
            },
            origin: credentials.seal(&context, attempt, &scope).unwrap(),
            route: RouteBudget {
                membership: membership.version,
                request: scope.request,
                attempt,
                destination: destination.clone(),
                remaining_attempts: 0,
                deadline: scope.deadline,
            },
        };
        let (request, binding) = forwarding.authenticate_request(request).unwrap();
        let mut effective = worker_scope.clone();
        effective.request = scope.request;
        effective.deadline = scope.deadline;
        // FuturesUnordered gives each completed ingress its own task waker, just
        // like the production ingress collection. No synthetic registrations.
        let server = server.clone();
        let mut pending = FuturesUnordered::new();
        pending.push(Box::pin(async move {
            server.dispatch(request, &effective).await
        }));
        let mut response = None;
        for _ in 0..100 {
            {
                let app = &harness.nodes[target].workers[0].app;
                let _local = app
                    .directory
                    .simulation_scope(Some((app.worker, app.coordinator.clone())));
                if let Poll::Ready(Some(result)) = std::pin::Pin::new(&mut pending)
                    .poll_next(&mut Context::from_waker(&wake::waker()))
                {
                    response = Some(result.unwrap());
                    break;
                }
            }
            harness.tick();
        }
        let verified = forwarding
            .verify_response(response.expect("bounded peer dispatch"), &binding)
            .unwrap();
        assert!(
            matches!(verified.response(), PeerResponse::Miss),
            "round {round}: expected Miss; overloaded={}",
            matches!(verified.response(), PeerResponse::Overloaded)
        );
        for worker in &harness.nodes[target].workers {
            assert_eq!(worker.runtime.admission.used(ResourceClass::Waiter), 0);
            assert_eq!(worker.runtime.admission.used(ResourceClass::Flight), 0);
            assert_eq!(worker.app.drivers.pending(), 0);
        }
    }
    assert!(worker_scope.check().is_ok());
}

/// Cluster size for wide read scenarios: every node reads from peers
/// directly over its pool's full mesh.
const WIDE_NODES: usize = 65;

/// Nodes that read in the healthy wide scenario.
const READERS: usize = 40;

pub(super) fn healthy_wide_page_reads() {
    let sim = SimOs::new();
    let clock = racer_io::SimClock::new(71);
    let env = &racer_io::Env::sim(&sim, clock.ctx(0));
    let mut harness = Harness::new(71, sim, clock, false);
    // Match the deployed 64 MiB per-worker payload budgets. A five-page layer
    // exceeds resident capacity and forces receive admission to reclaim idle data.
    harness.payload_regression = true;
    harness.update(1);
    for _ in 0..WIDE_NODES {
        harness.add(env, None);
    }
    for node in 0..READERS {
        let mut client = harness.request_on(1, true, false, node);
        client.first = 0;
        client.end = client.size;
        // Match client credit to this small payload budget. Delivered leases no
        // longer occupy the independent server acquisition window.
        client.request = format!("POST /v1/objects/{} HTTP/1.1\r\nHost: racer\r\nContent-Length: 0\r\nRacer-Page-Credits: 2\r\nRacer-Byte-Credits: {}\r\nIf-Match: {}\r\nRange: bytes=0-{}\r\nRacer-Metadata: dst opaque metadata\r\nAuthorization: Bearer dst-fixture\r\nConnection: close\r\n\r\n", key(1), 2 * PAGE_BYTES, client.tag, client.size - 1).into_bytes();
        harness.exchange(client, false);
    }
    assert_eq!(harness.coverage.success, READERS);
    assert_eq!(harness.coverage.failures, 0);
    assert_eq!(
        harness.coverage.bytes,
        READERS * (4 * PAGE_BYTES as usize + 257)
    );
}

pub(super) fn concurrent_wide_layers_diagnose_receive_pressure_and_recover() {
    let sim = SimOs::new();
    let clock = racer_io::SimClock::new(73);
    let env = &racer_io::Env::sim(&sim, clock.ctx(0));
    let mut harness = Harness::new(73, sim, clock, false);
    harness.concurrent_layers = true;
    for object in 1..=4 {
        harness.update(object);
    }
    for _ in 0..WIDE_NODES {
        harness.add(env, None);
    }
    // Exercise success, then controlled receive pressure after success headers,
    // then recovery on the same graphs, identities, disk, and connections.
    for pressure in [false, true, false] {
        let mut clients: Vec<_> = (1..=4).map(|object| {
            let mut client = harness.request_on(object, true, false, 0);
            client.first = 0;
            client.end = client.size;
            client.request = format!("POST /v1/objects/{} HTTP/1.1\r\nHost: racer\r\n{SUBSCRIPTION_FIELDS}If-Match: {}\r\nRange: bytes=0-{}\r\nRacer-Metadata: dst opaque metadata\r\nAuthorization: Bearer dst-fixture\r\nConnection: close\r\n\r\n", key(object), client.tag, client.size - 1).into_bytes();
            client
        }).collect();
        let mut charges = Vec::new();
        let mut injected = false;
        let before = harness.coverage.failures;
        for _ in 0..MAX_TURNS {
            harness.tick();
            for client in &mut clients {
                if !client.done && client.poll() {
                    harness.check(client, pressure);
                    client.fd.take();
                    client.done = true;
                }
            }
            if pressure
                && !injected
                && clients
                    .iter()
                    .any(|client| client.response.len() > 32768 && !client.done)
            {
                for node in &harness.nodes {
                    for worker in &node.workers {
                        worker.app.memory.evict_idle(usize::MAX).unwrap();
                        let admission = &worker.runtime.admission;
                        let free = admission.limit(ResourceClass::Ciphertext)
                            - admission.used(ResourceClass::Ciphertext);
                        if free != 0 {
                            charges.push(
                                admission
                                    .reserve(None, ResourceClass::Ciphertext, free)
                                    .unwrap(),
                            );
                        }
                    }
                }
                injected = true;
            }
            if clients.iter().all(|client| client.done) {
                break;
            }
        }
        assert!(
            clients.iter().all(|client| client.done),
            "concurrent layer reads stalled"
        );
        if pressure {
            assert!(injected);
            assert!(harness.coverage.failures > before);
            let mut diagnostics = String::new();
            for node in &harness.nodes {
                node.workers[0]
                    .app
                    .telemetry
                    .failures
                    .write(&mut diagnostics)
                    .unwrap();
            }
            assert!(
                diagnostics.contains("stage=Admission error=Overloaded"),
                "{diagnostics}"
            );
            assert!(diagnostics.contains("stage=NextSlice"), "{diagnostics}");
            assert!(diagnostics.contains("class: Ciphertext"), "{diagnostics}");
            assert!(
                diagnostics.contains("stage=CandidateResponse")
                    || diagnostics.contains("stage=PeerReceiveAdmission"),
                "{diagnostics}"
            );
        } else {
            assert_eq!(harness.coverage.failures, before);
        }
        drop(charges);
        harness.settle();
    }
    assert!(harness.coverage.secondary_worker_turns > 0);
    // Exact deterministic count under injected pressure. Delivery mode,
    // replica selection, receive charge sizes, and memory probes change turn
    // ordering, so this pins the default `spread` selection with aligned TCP
    // receive, which charges each body's whole pooled size class.
    assert_eq!(harness.coverage.success, 8);
}
