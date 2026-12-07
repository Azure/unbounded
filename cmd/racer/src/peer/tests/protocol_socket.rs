//! Signed envelopes, routing contracts, and real socket/session exchanges.

use super::*;
use racer_io::ring::IoBuffer;
use racer_wire::control::CacheId;

#[test]
fn changed_operation_credentials_replay_and_deadlines_fail() {
    let env = racer_io::Env::host();
    let signers = signers(&env);
    let sender = Forwarding::new(signers[0].clone());
    let receiver = Forwarding::new(signers[2].clone());
    let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
        crate::test_support::cluster::config(false).limits,
    )));
    let codec = codec(&admission);
    let local = request(&env, &admission, 1);
    let scope = local.origin.scope().clone();
    let (mut signed, _) = sender.sign_request(local).unwrap();
    signed
        .request
        .origin
        .authorization
        .as_mut()
        .unwrap()
        .ciphertext[0] ^= 1;
    assert!(receiver.verify_request(signed).is_err());
    let (signed, _) = sender.sign_request(request(&env, &admission, 2)).unwrap();
    let (envelope, _) = decode_envelope(
        encode_envelope(&signed.authentication, false, 0).unwrap(),
        false,
        &peer_wire::test_util::AnyChain,
    )
    .unwrap();
    receiver.verify_request(signed).unwrap();
    receiver
        .verify_request(codec.request(envelope, &scope).unwrap())
        .unwrap();
    let mut expired = request(&env, &admission, 3);
    expired.route.deadline = Deadline(Instant::now() - Duration::from_secs(1));
    assert!(matches!(
        request_scope(&expired, &scope),
        Err(Error::DeadlineExceeded)
    ));
    let local = request(&env, &admission, 4);
    let narrowed = request_scope(&local, &scope).unwrap();
    scope.cancel().unwrap();
    assert_eq!(narrowed.check(), Err(Error::Canceled));
}

#[test]
fn server_authenticates_before_copy_only_service_and_signs_failures() {
    use crate::http::Codec;
    use crate::runtime::Reactor;

    use crate::topology::Member;
    use crate::topology::Membership;

    use std::cell::Cell;
    use std::num::NonZeroU32;
    let env = racer_io::Env::host();
    struct Service(Rc<Cell<usize>>);
    impl server::LocalPageService for Service {
        fn serve_peer<'a>(
            &'a self,
            request: crate::peer::forwarding::VerifiedRequest,
            _: std::sync::Arc<crate::topology::Membership>,
            _: &'a RequestScope,
        ) -> crate::error::Operation<'a, PeerResponse> {
            Box::pin(async move {
                assert!(matches!(
                    request.request().operation,
                    Operation::Metadata {
                        mode: FetchMode::CopyOnly,
                        ..
                    }
                ));
                self.0.set(self.0.get() + 1);
                Err(Error::VersionUnavailable)
            })
        }
    }
    let signers = signers(&env);
    let sender = Forwarding::new(signers[0].clone());
    let destination = Rc::new(Forwarding::new(signers[2].clone()));
    let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
        crate::test_support::cluster::config(false).limits,
    )));
    let membership = Arc::new(
        Membership::validate(
            MembershipVersion(1),
            [A, B, C]
                .iter()
                .enumerate()
                .map(|(i, n)| Member {
                    node: NodeId((*n).into()),
                    shares: NonZeroU32::new(1).unwrap(),
                    peer_endpoint: format!("127.0.0.1:{}", 8000 + i),
                    rails: vec![],
                    site: String::new(),
                })
                .collect(),
        )
        .unwrap(),
    );
    let network = Rc::new(
        PeerNetwork::new(
            NodeId(C.into()),
            crate::test_support::published_membership(membership),
            racer_io::Clock::host(),
        )
        .unwrap(),
    );
    let relay = network.clone();
    let reactor = Rc::new(Reactor::new(admission.clone(), &env));
    let io = Rc::new(crate::http::new_io(
        reactor,
        Codec::new(65536),
        admission.clone(),
        16777232,
    ));
    let calls = Rc::new(Cell::new(0));
    let server = server::PeerServer::for_test(
        io,
        destination,
        admission.clone(),
        Rc::new(Service(calls.clone())),
        relay,
        Rc::new(codec(&admission)),
        signers[2].clone(),
    );
    let local = request(&env, &admission, 1);
    let scope = local.origin.scope().clone();
    let (mut forged, _) = sender.sign_request(local).unwrap();
    if let Some(head) = Arc::get_mut(&mut forged.authentication.original) {
        head.signature[0] ^= 1;
    }
    // The binding also retains the original Arc, so mutate the logical fields.
    forged.request.route.destination = NodeId(B.into());
    assert!(futures::executor::block_on(server.dispatch(forged, &scope)).is_err());
    assert_eq!(calls.get(), 0);
    let (valid, binding) = sender.sign_request(request(&env, &admission, 2)).unwrap();
    let response = futures::executor::block_on(server.dispatch(valid, &scope)).unwrap();
    assert_eq!(calls.get(), 1);
    assert!(matches!(
        sender
            .verify_response(response, &binding)
            .unwrap()
            .response(),
        PeerResponse::VersionUnavailable
    ));
}

#[test]
fn requester_and_server_negotiate_and_exchange_over_real_tcp() {
    let env = racer_io::Env::host();
    for case in [
        "success",
        "scope",
        "attempt",
        "membership",
        "cancel",
        "deadline",
    ] {
        signed_tcp_case(&env, case);
    }
}

fn signed_tcp_case(env: &racer_io::Env, case: &str) {
    use crate::topology::LinkHealth;
    use crate::topology::Member;
    use crate::topology::Membership;
    use crate::topology::Paths;
    use std::net::TcpListener;
    use std::task::Context;
    use std::task::Poll;
    struct Local;
    impl server::LocalPageService for Local {
        fn serve_peer<'a>(
            &'a self,
            request: crate::peer::forwarding::VerifiedRequest,
            _: std::sync::Arc<crate::topology::Membership>,
            scope: &'a RequestScope,
        ) -> crate::error::Operation<'a, PeerResponse> {
            Box::pin(async move {
                scope.check()?;
                // The authenticated request has its own budget, independent of
                // the server's five-second header cap.
                assert_eq!(scope.deadline.0, request.request().route.deadline.0);
                assert_eq!(
                    request
                        .request()
                        .origin
                        .authorization
                        .as_ref()
                        .unwrap()
                        .ciphertext,
                    vec![5; 32]
                );
                Ok(PeerResponse::Miss)
            })
        }
    }
    let (signers, _) = identities(env);
    let fixture = SocketFixture::new(env, 2);
    let transfers = fixture.transfers(signers[0].clone());
    let SocketFixture {
        admission,
        reactor,
        io,
        codec,
        ..
    } = fixture;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    // Missing authentication is rejected by the constructor's compile-fail test.
    assert_eq!(admission.used(ResourceClass::Connection), 0);
    let membership = Arc::new(
        Membership::validate(
            MembershipVersion(1),
            [A, C]
                .iter()
                .enumerate()
                .map(|(i, n)| Member {
                    node: NodeId((*n).into()),
                    shares: std::num::NonZeroU32::new(1).unwrap(),
                    peer_endpoint: if i == 1 {
                        address.to_string()
                    } else {
                        "127.0.0.1:9000".into()
                    },
                    rails: vec![],
                    site: String::new(),
                })
                .collect(),
        )
        .unwrap(),
    );
    let source_network = Rc::new(
        PeerNetwork::new(
            NodeId(A.into()),
            crate::test_support::published_membership(membership.clone()),
            racer_io::Clock::host(),
        )
        .unwrap(),
    );
    let destination_network = Rc::new(
        PeerNetwork::new(
            NodeId(C.into()),
            crate::test_support::published_membership(membership.clone()),
            racer_io::Clock::host(),
        )
        .unwrap(),
    );
    let destination_auth = Rc::new(Forwarding::new(signers[2].clone()));
    let metrics = crate::telemetry::Metrics::default();
    let adaptive = crate::peer::AdaptivePeers::new(
        Default::default(),
        metrics.clone(),
        racer_io::Clock::host(),
    )
    .unwrap();
    let paths = Rc::new(
        Paths::new(Rc::new(LinkHealth::on(env.ctx.clock.clone()))).with_peer_admission(adaptive),
    );
    let relay = destination_network.clone();
    let server = server::PeerServer::for_test(
        io,
        destination_auth,
        admission.clone(),
        Rc::new(Local),
        relay,
        codec,
        signers[2].clone(),
    )
    .with_request_timeout(Duration::from_secs(5));
    let health = paths.link_health();
    let requester = Requester::new(
        paths,
        Rc::new(Forwarding::new(signers[0].clone())),
        transfers,
        source_network,
    );
    let mut local = request(env, &admission, 1);
    let scope = local.origin.scope().clone();
    let expected = match case {
        "scope" => {
            local.route.request = RequestId([9; 16]);
            Some(Error::InvalidRequest)
        }
        "attempt" => {
            local.route.attempt = AttemptId([9; 16]);
            Some(Error::InvalidRequest)
        }
        "membership" => {
            local.route.membership = MembershipVersion(2);
            Some(Error::IncompatibleMembership)
        }
        "cancel" => {
            scope.cancel().unwrap();
            Some(Error::Canceled)
        }
        "deadline" => {
            local.route.deadline.0 = Instant::now();
            Some(Error::DeadlineExceeded)
        }
        _ => None,
    };
    if let Some(expected) = expected {
        let result = futures::executor::block_on(requester.request(local, membership, &scope));
        assert!(matches!(result, Err(error) if error == expected), "{case}");
        assert_eq!(admission.used(ResourceClass::Connection), 0, "{case}");
        assert_eq!(reactor.in_flight(), 0, "{case}");
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
            "{case} must fail before socket checkout"
        );
        return;
    }
    let listener_scope = RequestScope::host(
        RequestId([0; 16]),
        scope.deadline.0 + Duration::from_secs(60),
    )
    .unwrap();
    let server_work = async {
        let fd = reactor
            .accept(Rc::new(racer_io::ring::Descriptor::from(listener)), &scope)
            .await?;
        let connection = crate::http::from_accepted(fd, &admission)?;
        server.serve_connection(connection, &listener_scope).await?;
        Ok::<(), Error>(())
    };
    let exchange =
        async { futures::try_join!(requester.request(local, membership, &scope), server_work) };
    let mut exchange = std::pin::pin!(exchange);
    let mut context = Context::from_waker(futures::task::noop_waker_ref());
    let (response, ()) = loop {
        if let Poll::Ready(result) = std::future::Future::poll(exchange.as_mut(), &mut context) {
            break result.unwrap();
        }
        reactor.poll_budgeted(128).unwrap();
        reactor.wait(Duration::from_millis(1)).unwrap();
    };
    assert!(matches!(response.response(), PeerResponse::Miss));
    assert_eq!(
        metrics.count(crate::telemetry::Event::PeerAdmissionAccepted),
        1
    );
    assert_eq!(metrics.count(crate::telemetry::Event::PeerVerified), 1);
    assert_eq!(metrics.gauge(crate::telemetry::Gauge::PeerExchanges), 0);
    assert_eq!(
        health.tracked_links(),
        0,
        "application miss is not a broken link"
    );
}

#[test]
fn incoming_header_timeout_closes_silent_partial_and_idle_keepalive_peers() {
    use crate::http::Codec;
    use crate::runtime::Reactor;

    use std::future::Future;
    use std::io::Read;
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    use std::task::Context;
    use std::task::Poll;
    let env = racer_io::Env::host();

    struct Never;
    impl server::LocalPageService for Never {
        fn serve_peer<'a>(
            &'a self,
            _: crate::peer::forwarding::VerifiedRequest,
            _: std::sync::Arc<crate::topology::Membership>,
            _: &'a RequestScope,
        ) -> crate::error::Operation<'a, PeerResponse> {
            Box::pin(async { panic!("incomplete headers must not dispatch") })
        }
    }
    fn drive<T>(reactor: &Reactor, future: impl Future<Output = T>) -> T {
        let mut future = std::pin::pin!(future);
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        // Harness watchdog only, not an assertion about timeout latency.
        let watchdog = Instant::now() + Duration::from_secs(10);
        loop {
            if let Poll::Ready(result) = future.as_mut().poll(&mut cx) {
                return result;
            }
            assert!(Instant::now() < watchdog, "peer exchange did not finish");
            reactor.poll_budgeted(128).unwrap();
            reactor.wait(Duration::from_millis(1)).unwrap();
        }
    }

    // The long listener would trip the watchdog if header timeout wiring were
    // absent. The short listener case verifies the opposite deadline ordering.
    for case in [
        "silent", "partial", "trickle", "idle", "listener", "cancel", "drop",
    ] {
        let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
            crate::test_support::cluster::config(false).limits,
        )));
        let reactor = Rc::new(Reactor::new(admission.clone(), &env));
        reactor.init().unwrap();
        let baseline = admission.used(ResourceClass::RequestContext);
        let io = Rc::new(crate::http::new_io(
            reactor.clone(),
            Codec::new(protocol::MAX_ENVELOPE_HEAD),
            admission.clone(),
            crate::model::PAGE_BYTES + 16,
        ));
        let (signers, _) = identities(&env);
        let forwarding = Rc::new(Forwarding::new(signers[2].clone()));
        let relay = Rc::new(
            PeerNetwork::new(
                signers[2].node().clone(),
                Arc::new(crate::control::cell::PublicationCell::new(
                    crate::control::Snapshot::retention(2),
                )),
                racer_io::Clock::host(),
            )
            .unwrap(),
        );
        let mut server = server::PeerServer::for_test(
            io.clone(),
            forwarding,
            admission.clone(),
            Rc::new(Never),
            relay,
            Rc::new(codec(&admission)),
            signers[2].clone(),
        )
        .with_request_timeout(if matches!(case, "listener" | "cancel" | "drop") {
            Duration::from_secs(60)
        } else if case == "idle" {
            Duration::from_secs(5)
        } else {
            Duration::from_millis(30)
        });
        let scope = RequestScope::host(
            RequestId([7; 16]),
            Instant::now()
                + if case == "listener" {
                    Duration::from_millis(30)
                } else {
                    Duration::from_secs(60)
                },
        )
        .unwrap();
        let (socket, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut connection = crate::http::from_accepted(socket.into(), &admission).unwrap();
        if case == "idle" {
            let client =
                crate::http::from_accepted(peer.try_clone().unwrap().into(), &admission).unwrap();
            let (client, accepted) = drive(&reactor, async {
                futures::try_join!(
                    crate::peer::protocol::connect(
                        &io,
                        client,
                        signers[0].clone(),
                        signers[2].node(),
                        &scope
                    ),
                    crate::peer::protocol::accept(&io, connection, signers[2].clone(), &scope)
                )
            })
            .unwrap();
            connection = accepted;
            drop(client);
            server = server.with_request_timeout(Duration::from_millis(30));
        }
        if matches!(case, "partial" | "trickle") {
            peer.write_all(b"POST /racer/peer/v1/request HTTP/1.1\r\nRacer-")
                .unwrap();
        }
        let mut work = server.serve_connection(connection, &scope);
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert!(work.as_mut().poll(&mut cx).is_pending());
        assert_eq!(admission.used(ResourceClass::Connection), 1);
        assert!(admission.used(ResourceClass::RequestContext) > baseline);
        assert_eq!(reactor.in_flight(), 1);
        if case == "silent" {
            reactor.poll_budgeted(128).unwrap();
            // Let the header deadline pass without driving completion. Expiry
            // alone must not release resources still owned by the reactor.
            std::thread::sleep(Duration::from_millis(30));
            assert_eq!(admission.used(ResourceClass::Connection), 1);
            assert!(admission.used(ResourceClass::RequestContext) > baseline);
            assert_eq!(reactor.in_flight(), 1);
        }
        if matches!(case, "cancel" | "drop") {
            reactor.poll_budgeted(128).unwrap();
            scope.cancel().unwrap();
            // Cancellation cannot release the socket or staging before its CQE
            // fence, even when the whole peer exchange future is abandoned.
            assert_eq!(admission.used(ResourceClass::Connection), 1);
            assert!(admission.used(ResourceClass::RequestContext) > baseline);
        }
        if case == "drop" {
            drop(work);
            assert_eq!(admission.used(ResourceClass::Connection), 1);
            assert!(admission.used(ResourceClass::RequestContext) > baseline);
        } else {
            let expected = if case == "cancel" {
                Error::Canceled
            } else {
                Error::DeadlineExceeded
            };
            let result = drive(
                &reactor,
                futures::future::poll_fn(|cx| {
                    let result = work.as_mut().poll(cx);
                    if result.is_pending() && case == "trickle" {
                        // Continued progress must not renew receive_head's budget.
                        peer.write_all(b"x").unwrap();
                    }
                    result
                }),
            );
            assert!(matches!(result, Err(error) if error == expected), "{case}");
            drop(work);
        }
        drive(&reactor, reactor.drain()).unwrap();
        assert_eq!(reactor.in_flight(), 0);
        assert_eq!(admission.used(ResourceClass::Connection), 0);
        assert_eq!(
            admission.used(ResourceClass::RequestContext),
            baseline + io.retained_buffer_bytes()
        );
        let closed = peer.read(&mut [0; 1]);
        assert!(
            matches!(closed, Ok(0))
                || closed.is_err_and(|error| error.kind() == std::io::ErrorKind::ConnectionReset),
            "{case}"
        );
    }
}

#[test]
fn real_http_ciphertext_fragmentation_pool_reuse_and_truncation() {
    use crate::http::Codec;
    use crate::http::Endpoint;
    use crate::model::ExpiresAt;
    use crate::model::ObjectMetadata;
    use crate::model::PageEnvelope;
    use crate::peer::forwarding::ForwardedHead;
    use crate::peer::protocol;
    use crate::rdma;
    use crate::rdma::TransportPlan;
    use crate::runtime::Reactor;
    use crate::topology::Member;
    use crate::topology::Membership;
    use crate::topology::Route;
    use racer_wire::control::RailId;
    use racer_wire::control::RailMapping;
    use std::net::TcpListener;
    use std::task::Context;
    use std::task::Poll;
    let env = racer_io::Env::host();
    let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
        crate::test_support::cluster::config(false).limits,
    )));
    let reactor = Rc::new(Reactor::new(admission.clone(), &env));
    let io = Rc::new(crate::http::new_io(
        reactor.clone(),
        Codec::new(64 * 1024),
        admission.clone(),
        crate::model::PAGE_BYTES + 16,
    ));
    let pool = Rc::new(crate::http::new_pool(reactor.clone(), admission.clone(), 1));
    let signers = signers(&env);
    let transfers = transport::Transfers::new(
        pool,
        io.clone(),
        admission.clone(),
        Rc::new(codec(&admission)),
        signers[0].clone(),
    );
    let buffers = BufferPool::new(admission.clone());
    let version = ObjectVersion {
        object: ObjectId {
            cache: CacheId(CACHE.into()),
            key: CacheKey([3; 32]),
        },
        etag: StrongEtag::parse(b"\"v1\"").unwrap(),
    };
    let body = vec![0x9a; 8192 + 16];
    let envelope = PageEnvelope {
        page_size: racer_wire::object::PageSize::DEFAULT,
        cipher: crate::model::PageCipher::Xaes256Gcm,
        page: PageId {
            version: version.clone(),
            number: PageNumber(0),
        },
        key_id: KeyId([1; 16]),
        nonce: Nonce([2; 24]),
        plaintext_length: 8192,
        ciphertext_length: body.len() as u32,
    };
    let page = buffers
        .ciphertext(
            admission
                .reserve(
                    Some(&CacheId(CACHE.into())),
                    ResourceClass::Ciphertext,
                    body.len(),
                )
                .unwrap(),
            envelope,
            body.clone(),
        )
        .unwrap();
    let response = PeerResponse::Page {
        metadata: ObjectMetadata {
            content_type: None,
            version,
            length: 8192,
            expires_at: ExpiresAt::from_system_time(std::time::UNIX_EPOCH).unwrap(),
        },
        ciphertext: page,
    };
    let mut head =
        protocol::response_head(&response, &[3; 32], &[NodeId(A.into()), NodeId(C.into())])
            .unwrap();
    protocol::push(&mut head, "racer-receiver", A);
    let authentication = ForwardedHead {
        original: Arc::new(signers[2].sign(head).unwrap()),
    };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = Endpoint::Peer(listener.local_addr().unwrap().to_string());
    let expected = body.clone();
    let membership = Arc::new(
        Membership::validate(
            MembershipVersion(1),
            [A, C]
                .into_iter()
                .map(|node| Member {
                    node: NodeId(node.into()),
                    shares: std::num::NonZeroU32::new(1).unwrap(),
                    peer_endpoint: listener.local_addr().unwrap().to_string(),
                    rails: vec![RailMapping {
                        rail: RailId(0),
                        device: "fabric".into(),
                        port: 1,
                        gid: None,
                        numa_node: None,
                    }],
                    site: "same-site".into(),
                })
                .collect(),
        )
        .unwrap(),
    );
    let route = Route {
        membership: membership.clone(),
        nodes: vec![NodeId(A.into()), NodeId(C.into())],
    };
    let scope =
        RequestScope::host(RequestId([7; 16]), Instant::now() + Duration::from_secs(30)).unwrap();
    let server = async {
        use racer_io::ring::IoBuffer;
        let fd = reactor
            .accept(Rc::new(racer_io::ring::Descriptor::from(listener)), &scope)
            .await?;
        let conn = crate::http::from_accepted(fd, &admission)?;
        let mut conn = crate::peer::protocol::accept(&io, conn, signers[2].clone(), &scope).await?;
        for attempt in 0..3 {
            let mut received = io.receive_head(conn, &scope).await?;
            assert!(
                transport::detach(&mut received.value, &peer_wire::test_util::AnyChain)?.is_none(),
                "no native control without capability"
            );
            conn = received.connection;
            conn = io
                .send_head(
                    conn,
                    encode_envelope(&authentication, true, body.len())?,
                    &scope,
                )
                .await?
                .connection;
            let bytes = if attempt == 2 { &body[..5] } else { &body[..] };
            for chunk in bytes.chunks(257) {
                let mut buffer = io.buffer(chunk.len())?;
                buffer.bytes_mut()?.copy_from_slice(chunk);
                conn = io.write_body(conn, buffer, &scope).await?.lease;
            }
            if attempt != 2 {
                conn.finish_exchange()?;
            }
        }
        Ok::<_, Error>(())
    };
    let client = async {
        for attempt in 0..3 {
            let mut local = request(&env, &admission, attempt);
            let page = match &response {
                PeerResponse::Page { ciphertext, .. } => ciphertext.envelope().page.clone(),
                _ => unreachable!(),
            };
            let plan =
                rdma::select_hop(&route, &page, &NodeId(A.into()), &NodeId(C.into())).unwrap();
            assert_eq!(plan, TransportPlan::Rdma { rail: RailId(0) });
            local.operation = Operation::Page {
                page,
                mode: FetchMode::CopyOnly,
            };
            let scope = local.origin.scope().clone();
            let (signed, _) = Forwarding::new(signers[0].clone())
                .sign_request(local)
                .unwrap();
            // A proposed native route without native capability must complete the
            // real signed exchange over HTTP, not merely pass a selector test.
            let result = transfers
                .exchange_timed(
                    endpoint.clone(),
                    signed,
                    plan,
                    Some(membership.clone()),
                    None,
                    Rc::new(std::cell::Cell::new(false)),
                    None,
                    &scope,
                )
                .await;
            if attempt == 2 {
                assert!(result.is_err());
            } else {
                let transport::RelayResponse::Complete(response) = result.unwrap();
                match response.response {
                    PeerResponse::Page { ciphertext, .. } => {
                        assert_eq!(ciphertext.bytes(), expected)
                    }
                    _ => panic!("wrong response"),
                }
            }
        }
        Ok::<_, Error>(())
    };
    {
        let mut operation = std::pin::pin!(async { futures::try_join!(client, server) });
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        loop {
            if let Poll::Ready(result) = std::future::Future::poll(operation.as_mut(), &mut cx) {
                result.unwrap();
                break;
            }
            reactor.poll_budgeted(128).unwrap();
            reactor.wait(Duration::from_millis(1)).unwrap();
        }
    }
}
#[test]
fn outbound_lease_routes_without_registry_and_rejects_non_neighbors() {
    use crate::topology::Member;
    use crate::topology::Membership;
    let env = racer_io::Env::host();
    // Two overlapping pools: node 0 links only to the first pool.
    let membership = Arc::new(
        Membership::validate_with_pools(
            MembershipVersion(7),
            (0..300)
                .map(|index| Member {
                    node: NodeId(format!("node-{index:06}")),
                    shares: std::num::NonZeroU32::new(1).unwrap(),
                    peer_endpoint: format!("127.0.0.1:{}", 8000 + index),
                    rails: vec![],
                    site: String::new(),
                })
                .collect(),
            vec![
                racer_wire::control::Pool {
                    id: racer_wire::control::PoolId("sel-left".into()),
                    rank: 0,
                    members: Some((0..200).collect()),
                    caches: vec![],
                },
                racer_wire::control::Pool {
                    id: racer_wire::control::PoolId("sel-right".into()),
                    rank: 0,
                    members: Some((150..300).collect()),
                    caches: vec![],
                },
            ],
            None,
        )
        .unwrap(),
    );
    let local = membership.members()[0].node.clone();
    let network = PeerNetwork::new(
        local.clone(),
        Arc::new(crate::control::cell::PublicationCell::new(
            crate::control::Snapshot::retention(2),
        )),
        racer_io::Clock::host(),
    )
    .unwrap();
    assert!(matches!(
        network.membership(membership.version),
        Err(Error::IncompatibleMembership)
    ));
    let neighbors = membership.neighbors(&local).unwrap();
    assert!(neighbors.len() < membership.members().len() - 1);
    assert!(neighbors.len() <= membership.inner.max_degree());
    for member in membership.members() {
        let endpoint = network.endpoint(&membership, &member.node);
        if neighbors.contains(&member.node) {
            assert_eq!(
                endpoint.unwrap(),
                crate::http::Endpoint::Peer(member.peer_endpoint.clone())
            );
        } else {
            assert!(matches!(endpoint, Err(Error::InvalidRequest)));
        }
    }
    let admission = flow_control::Quotas::new(crate::admission::AdmissionPolicy::new(
        crate::test_support::cluster::config(false).limits,
    ));
    let mut request = request(&env, &admission, 1);
    assert_eq!(
        super::check_membership(&request, &membership),
        Err(Error::IncompatibleMembership)
    );
    request.route.membership = membership.version;
    assert_eq!(super::check_membership(&request, &membership), Ok(()));
}

mod established_sessions {
    use super::*;
    use crate::http::Codec;
    use crate::http::ConnectionLease;
    use crate::http::HttpIo;
    use crate::peer::protocol as p;
    use crate::peer::protocol as connection;
    use crate::runtime::Reactor;

    use crate::topology::Member;
    use crate::topology::Membership;

    use std::cell::Cell;
    use std::future::Future;
    use std::os::unix::net::UnixStream;
    use std::task::Context;
    use std::task::Poll;

    struct CountedService(Rc<Cell<usize>>);
    impl server::LocalPageService for CountedService {
        fn serve_peer<'a>(
            &'a self,
            _: crate::peer::forwarding::VerifiedRequest,
            _: std::sync::Arc<crate::topology::Membership>,
            _: &'a RequestScope,
        ) -> crate::error::Operation<'a, PeerResponse> {
            Box::pin(async {
                self.0.set(self.0.get() + 1);
                Ok(PeerResponse::Miss)
            })
        }
    }
    struct Fixture {
        _outbound: NoOutbound,
        admission: Rc<flow_control::Quotas<AdmissionPolicy>>,
        reactor: Rc<Reactor>,
        io: Rc<HttpIo>,
        server: server::PeerServer,
        signers: Vec<Rc<Signatures>>,
        calls: Rc<Cell<usize>>,
        scope: RequestScope,
    }
    impl Fixture {
        fn new(env: &racer_io::Env) -> Self {
            Self::with_forwarding(env, |signers| Forwarding::new(signers[2].clone()))
        }
        fn with_forwarding(
            env: &racer_io::Env,
            forwarding: impl FnOnce(&[Rc<Signatures>]) -> Forwarding,
        ) -> Self {
            let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
                crate::test_support::cluster::config(false).limits,
            )));
            let reactor = Rc::new(Reactor::new(admission.clone(), env));
            reactor.init().unwrap();
            let io = Rc::new(crate::http::new_io(
                reactor.clone(),
                Codec::new(protocol::MAX_ENVELOPE_HEAD),
                admission.clone(),
                crate::model::PAGE_BYTES + 16,
            ));
            let signers = signers(env);
            let forwarding = Rc::new(forwarding(&signers));
            let calls = Rc::new(Cell::new(0));
            let service = Rc::new(CountedService(calls.clone()));
            let membership = Arc::new(
                Membership::validate(
                    MembershipVersion(1),
                    [A, C]
                        .iter()
                        .enumerate()
                        .map(|(i, n)| Member {
                            node: NodeId((*n).into()),
                            shares: std::num::NonZeroU32::new(1).unwrap(),
                            peer_endpoint: format!("127.0.0.1:{}", 9000 + i),
                            rails: vec![],
                            site: String::new(),
                        })
                        .collect(),
                )
                .unwrap(),
            );
            let network = Rc::new(
                PeerNetwork::new(
                    NodeId(C.into()),
                    crate::test_support::published_membership(membership),
                    racer_io::Clock::host(),
                )
                .unwrap(),
            );
            let outbound = NoOutbound::new(env, signers[2].clone(), network.clone());
            let relay = network.clone();
            let server = server::PeerServer::for_test(
                io.clone(),
                forwarding,
                admission.clone(),
                service,
                relay,
                Rc::new(codec(&admission)),
                signers[2].clone(),
            );
            Self {
                _outbound: outbound,
                admission,
                reactor,
                io,
                server,
                signers,
                calls,
                scope: RequestScope::host(
                    RequestId([7; 16]),
                    Instant::now() + Duration::from_secs(30),
                )
                .unwrap(),
            }
        }
        fn drive<T>(&self, work: impl Future<Output = T>) -> T {
            let mut work = std::pin::pin!(work);
            let mut cx = Context::from_waker(futures::task::noop_waker_ref());
            loop {
                if let Poll::Ready(result) = work.as_mut().poll(&mut cx) {
                    return result;
                }
                self.scope.check().unwrap();
                self.reactor.poll_budgeted(128).unwrap();
                self.reactor.wait(Duration::from_millis(1)).unwrap();
            }
        }
        fn sockets(&self) -> (ConnectionLease, ConnectionLease) {
            let (a, b) = UnixStream::pair().unwrap();
            (
                crate::http::from_accepted(a.into(), &self.admission).unwrap(),
                crate::http::from_accepted(b.into(), &self.admission).unwrap(),
            )
        }
        fn frame(&self, env: &racer_io::Env, large: bool) -> http1::MessageHead {
            let mut request = request(env, &self.admission, 1);
            if large {
                request.origin.metadata =
                    Some(crate::security::OpaqueMetadata::from_header(&vec![b'm'; 8192]).unwrap());
                request.origin.authorization.as_mut().unwrap().ciphertext = vec![5; 8208];
            }
            let (signed, _) = Forwarding::new(self.signers[0].clone())
                .sign_request(request)
                .unwrap();
            encode_envelope(&signed.authentication, false, 0).unwrap()
        }
        // First successful dispatch uses the production server's accept path.
        fn first(&self, env: &racer_io::Env) -> (ConnectionLease, ConnectionLease) {
            let (a, b) = self.sockets();
            self.drive(async {
                let client = async {
                    let a = connection::connect(
                        &self.io,
                        a,
                        self.signers[0].clone(),
                        self.signers[2].node(),
                        &self.scope,
                    )
                    .await?;
                    let response = self
                        .io
                        .exchange_head(a, self.frame(env, false), &self.scope)
                        .await?;
                    let mut a = response.connection;
                    a.finish_exchange()?;
                    Ok::<_, Error>(a)
                };
                futures::try_join!(client, self.server.serve_connection(b, &self.scope))
            })
            .unwrap()
        }
    }

    #[test]
    fn crypto_queue_full_answers_unsigned_overload_before_verification() {
        use std::num::NonZeroUsize;
        let env = racer_io::Env::host();
        let (crypto_io, _port) =
            crate::security::pair(crate::model::WorkerId(0), 1, NonZeroUsize::new(1).unwrap());
        let client = Rc::new(crate::security::CryptoClient::new(crypto_io));
        let f = Fixture::with_forwarding(&env, |signers| {
            Forwarding::with_crypto(signers[2].clone(), client.clone())
        });
        // Fill the one port slot and the one admission waiter; nothing completes them.
        let forwarding = Forwarding::with_crypto(f.signers[2].clone(), client.clone());
        let signed = |n| {
            Forwarding::new(f.signers[0].clone())
                .sign_request(request(&env, &f.admission, n))
                .unwrap()
                .0
        };
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        let mut held = Vec::new();
        for n in 2..4 {
            let mut verify = Box::pin(forwarding.verify_request_async(signed(n), &f.scope));
            assert!(verify.as_mut().poll(&mut cx).is_pending());
            held.push(verify);
        }
        let (a, b) = f.sockets();
        let (response, served) = f.drive(async {
            let client = async {
                let a = connection::connect(
                    &f.io,
                    a,
                    f.signers[0].clone(),
                    f.signers[2].node(),
                    &f.scope,
                )
                .await?;
                f.io.exchange_head(a, f.frame(&env, false), &f.scope).await
            };
            futures::join!(client, f.server.serve_connection(b, &f.scope))
        });
        let response = response.unwrap();
        // The answer is the bare unsigned overload head: no envelope, no body.
        assert!(peer_wire::is_overloaded(&response.value));
        assert_eq!(response.connection.remaining_body(), Some(0));
        // The holder keeps the connection, so the sender pools it (`Transfers::exchange`) rather
        // than closing it into `TIME_WAIT` on every shed.
        let mut connection = response.connection;
        connection.finish_exchange().unwrap();
        assert!(connection.is_reusable());
        assert!(served.is_ok(), "{:?}", served.err());
        assert_eq!(f.calls.get(), 0, "an unverified request reached service");
        drop(held);
    }

    #[test]
    fn established_server_rejects_duplicate_wrong_direction_session_and_corruption_before_dispatch()
    {
        let env = racer_io::Env::host();
        for attack in ["duplicate", "direction", "session", "signature"] {
            let f = Fixture::new(&env);
            let baseline = f.admission.used(ResourceClass::RequestContext);
            let (mut a, b) = f.first(&env);
            assert_eq!(f.calls.get(), 1);
            let mut head = a
                .state_mut()
                .session
                .as_mut()
                .unwrap()
                .sign(f.frame(&env, false))
                .unwrap();
            // Re-sign incorrect bindings with the real peer key. Rejection must
            // test ordering/session/direction rather than signature corruption.
            if attack != "signature" {
                let (name, value) = match attack {
                    "duplicate" => ("racer-sequence", "1".to_owned()),
                    "direction" => ("racer-direction", "1".to_owned()),
                    _ => ("racer-session", p::binary(&[0; 32])),
                };
                head.headers
                    .iter_mut()
                    .find(|h| h.name == name)
                    .unwrap()
                    .value = value.into_bytes();
                head.headers.retain(|h| {
                    !matches!(
                        h.name.as_str(),
                        "signature"
                            | "signature-input"
                            | "racer-profile"
                            | "racer-cluster"
                            | "racer-signer"
                            | "racer-certificate"
                            | "racer-chains"
                            | "racer-timestamp"
                    )
                });
                head = f.signers[0].sign_fields(head).unwrap().head;
            } else {
                let signature = &mut head
                    .headers
                    .iter_mut()
                    .find(|h| h.name == "signature")
                    .unwrap()
                    .value;
                signature[8] = if signature[8] == b'A' { b'B' } else { b'A' };
            }
            let bytes = Codec::new(protocol::MAX_ENVELOPE_HEAD)
                .encode_head(&head)
                .unwrap();
            let mut buffer = f.io.buffer(bytes.len()).unwrap();
            buffer.bytes_mut().unwrap().copy_from_slice(&bytes);
            let (sent, received) = f.drive(async {
                futures::join!(
                    f.reactor.send(a.socket(), buffer, a, &f.scope),
                    f.server.serve_connection(b, &f.scope)
                )
            });
            assert!(sent.is_ok());
            assert!(
                matches!(received, Err(Error::Replay | Error::Unauthorized)),
                "{attack}"
            );
            assert_eq!(f.calls.get(), 1, "{attack} reached service");
            drop(sent);
            f.drive(f.reactor.drain()).unwrap();
            assert_eq!(f.admission.used(ResourceClass::Connection), 0);
            assert_eq!(
                f.admission.used(ResourceClass::RequestContext),
                baseline + f.io.retained_buffer_bytes()
            );
        }
    }

    #[test]
    fn partial_signed_head_cancel_closes_socket_and_fresh_handshake_dispatches() {
        use std::os::fd::AsRawFd;
        let env = racer_io::Env::host();
        let f = Fixture::new(&env);
        let baseline = f.admission.used(ResourceClass::RequestContext);
        let (a, b) = f.first(&env);
        let socket = a.socket();
        let size: libc::c_int = 1024;
        // SAFETY: setsockopt synchronously reads this correctly sized integer.
        assert_eq!(
            unsafe {
                libc::setsockopt(
                    socket.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_SNDBUF,
                    (&size as *const libc::c_int).cast(),
                    std::mem::size_of_val(&size) as _,
                )
            },
            0
        );
        drop(socket);
        let scope = RequestScope::host(f.scope.request, f.scope.deadline.0).unwrap();
        let mut sending = f.io.send_head(a, f.frame(&env, true), &scope);
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert!(sending.as_mut().poll(&mut cx).is_pending());
        let mut prefix = vec![0; 65536];
        let count = loop {
            f.reactor.poll_budgeted(128).unwrap();
            assert!(sending.as_mut().poll(&mut cx).is_pending());
            // SAFETY: recv writes within prefix; PEEK leaves partial bytes for
            // the production server to consume after cancellation closes sender.
            let n = unsafe {
                libc::recv(
                    b.socket().as_raw_fd(),
                    prefix.as_mut_ptr().cast(),
                    prefix.len(),
                    libc::MSG_PEEK | libc::MSG_DONTWAIT,
                )
            };
            if n > 0 {
                break n as usize;
            }
            f.scope.check().unwrap();
        };
        assert!(prefix[..count].starts_with(b"POST "));
        assert!(!prefix[..count].windows(4).any(|w| w == b"\r\n\r\n"));
        scope.cancel().unwrap();
        assert!(matches!(f.drive(sending), Err(Error::Canceled)));
        assert!(matches!(
            f.drive(f.server.serve_connection(b, &f.scope)),
            Err(Error::Io)
        ));
        assert_eq!(f.calls.get(), 1);
        assert_eq!(f.reactor.in_flight(), 0);
        assert_eq!(f.admission.used(ResourceClass::Connection), 0);
        assert_eq!(
            f.admission.used(ResourceClass::RequestContext),
            baseline + f.io.retained_buffer_bytes()
        );
        // A newly handshaken socket starts at sequence one and dispatches normally.
        drop(f.first(&env));
        assert_eq!(f.calls.get(), 2);
        assert_eq!(f.admission.used(ResourceClass::Connection), 0);
        assert_eq!(
            f.admission.used(ResourceClass::RequestContext),
            baseline + f.io.retained_buffer_bytes()
        );
    }
}

/// An owner already writing `hot_page_threshold()` bodies of a page, at
/// least half of all bodies it writes, serves other pool members until the
/// exempt cap and then answers a signed `Overloaded` without calling the page
/// service. Every pool is one full mesh, so every requester counts as the
/// owner's column mate.
#[test]
fn hot_page_owner_serves_requesters_up_to_the_exempt_cap() {
    let env = racer_io::Env::host();
    hot_page_shedding(&env, true);
}

/// Drive a hot owner C with requester A, where A is in C's mesh column of the
/// cache's pool exactly when `mate`.
fn hot_page_shedding(env: &racer_io::Env, mate: bool) {
    use crate::http::Codec;
    use crate::runtime::Reactor;

    use crate::topology::Member;
    use crate::topology::Membership;

    use std::cell::Cell;
    use std::num::NonZeroU32;
    let hot = crate::peer::server::hot_page_threshold();
    type Counters =
        Rc<std::cell::RefCell<racer_core::read::serve::ServeDecision<crate::model::PageId>>>;
    /// Counts served requests and records the requested page's hot-page count while serving.
    struct Service(
        Rc<Cell<usize>>,
        Rc<std::cell::RefCell<Option<Counters>>>,
        Rc<Cell<usize>>,
    );
    impl server::LocalPageService for Service {
        fn serve_peer<'a>(
            &'a self,
            request: crate::peer::forwarding::VerifiedRequest,
            _: std::sync::Arc<crate::topology::Membership>,
            _: &'a RequestScope,
        ) -> crate::error::Operation<'a, PeerResponse> {
            Box::pin(async move {
                self.0.set(self.0.get() + 1);
                if let (Some(counters), Operation::Page { page, .. }) =
                    (&*self.1.borrow(), &request.request().operation)
                {
                    self.2.set(counters.borrow().streaming(page).0);
                }
                Ok(PeerResponse::Miss)
            })
        }
    }
    let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
        crate::test_support::cluster::config(false).limits,
    )));
    // 80 members, so the pool has several columns. The requester is the
    // first neighbor of C past A, B, and C that is in C's column exactly
    // when `mate` (column mates are never shed).
    let nodes: Vec<String> = [A, B, C]
        .iter()
        .map(|n| (*n).to_owned())
        .chain((4..80).map(|i| format!("{i:08}-1111-4111-8111-111111111111")))
        .collect();
    let membership = Arc::new(
        Membership::validate(
            MembershipVersion(1),
            nodes
                .iter()
                .enumerate()
                .map(|(i, n)| Member {
                    node: NodeId(n.clone()),
                    shares: NonZeroU32::new(1).unwrap(),
                    peer_endpoint: format!("127.0.0.1:{}", 8000 + i),
                    rails: vec![],
                    site: String::new(),
                })
                .collect(),
        )
        .unwrap(),
    );
    let requester_name = nodes[3..]
        .iter()
        .find(|n| {
            let (owner, node) = (NodeId(C.into()), NodeId((*n).clone()));
            // A direct requester must be one of C's mesh neighbors.
            membership.is_neighbor(&owner, &node)
        })
        .expect("a requester in or outside C's column as asked")
        .as_str();
    let signers: Vec<_> = crate::test_support::security::identities(
        env,
        ClusterId(CLUSTER.into()),
        &[A, B, C, requester_name].map(|name| NodeId(name.into())),
        || crate::test_support::security::mac_test_key(CACHE),
    )
    .into_iter()
    .map(|identity| identity.signatures)
    .collect();
    let destination = Rc::new(Forwarding::new(signers[2].clone()));
    let sender = Forwarding::new(signers[3].clone());
    let network = Rc::new(
        PeerNetwork::new(
            NodeId(C.into()),
            crate::test_support::published_membership(membership.clone()),
            racer_io::Clock::host(),
        )
        .unwrap(),
    );
    let relay = network.clone();
    let io = Rc::new(crate::http::new_io(
        Rc::new(Reactor::new(admission.clone(), env)),
        Codec::new(65536),
        admission.clone(),
        16777232,
    ));
    let calls = Rc::new(Cell::new(0));
    let counters = Rc::new(std::cell::RefCell::new(None));
    let seen = Rc::new(Cell::new(0));
    let server = server::PeerServer::for_test(
        io,
        destination,
        admission.clone(),
        Rc::new(Service(calls.clone(), counters.clone(), seen.clone())),
        relay,
        Rc::new(codec(&admission)),
        signers[2].clone(),
    );
    let object = ObjectId {
        cache: CacheId(CACHE.into()),
        key: CacheKey([3; 32]),
    };
    let page_id = |number: u64| crate::model::PageId {
        version: crate::model::ObjectVersion {
            object: object.clone(),
            etag: crate::model::StrongEtag::test_value("v1"),
        },
        number: PageNumber(number),
    };
    // Pages C owns that A does not, and pages neither owns.
    let placement = crate::topology::Placement::new(64);
    let mut shed_page = None;
    let mut foreign_page = None;
    for number in 0..4096 {
        let owners = placement
            .rank(membership.clone(), &object, PageNumber(number))
            .ordered;
        let owns = |n: &str| owners.contains(&NodeId(n.into()));
        match (owns(C), owns(requester_name)) {
            (true, false) => shed_page = shed_page.or(Some(number)),
            (false, false) => foreign_page = foreign_page.or(Some(number)),
            _ => {}
        }
    }
    let (shed_page, foreign_page) = (shed_page.unwrap(), foreign_page.unwrap());
    let mut attempt = 0u8;
    let mut ask = |number: u64| {
        attempt += 1;
        let mut request = request(env, &admission, attempt);
        request.operation = Operation::Page {
            page: page_id(number),
            mode: FetchMode::CopyOnly,
        };
        let scope = request.origin.scope().clone();
        let (signed, binding) = sender.sign_request(request).unwrap();
        let response = futures::executor::block_on(server.dispatch(signed, &scope)).unwrap();
        matches!(
            sender
                .verify_response(response, &binding)
                .unwrap()
                .response(),
            PeerResponse::Overloaded
        )
    };
    *counters.borrow_mut() = Some(server.serve_counters());
    // Below the threshold every page is served. The admitted request counts toward the page's
    // fan-in while it is served, so requests waiting on a cold page's fill are counted before
    // their bodies start.
    let held = server.hold_streaming(&page_id(shed_page), hot - 1);
    assert!(!ask(shed_page));
    assert_eq!(calls.get(), 1);
    assert_eq!(seen.get(), hot);
    assert_eq!(server.streaming(&page_id(shed_page)), (hot - 1, hot - 1));
    drop(held);
    assert_eq!(server.streaming(&page_id(shed_page)), (0, 0));
    // At the threshold a non-owner outside C's column is shed unserved, and
    // a column mate is served.
    let held = server.hold_streaming(&page_id(shed_page), hot);
    assert_eq!(server.streaming(&page_id(shed_page)), (hot, hot));
    assert_eq!(ask(shed_page), !mate);
    let served = if mate { 2 } else { 1 };
    assert_eq!(calls.get(), served);
    // Not while the page is less than half of what the owner is writing.
    let other = server.hold_streaming(&page_id(foreign_page), hot + 1);
    assert!(!ask(shed_page));
    assert_eq!(calls.get(), served + 1);
    drop((held, other));
    // A node that does not own the page (for example a helper) never sheds.
    let held = server.hold_streaming(&page_id(foreign_page), hot);
    assert!(!ask(foreign_page));
    assert_eq!(calls.get(), served + 2);
    drop(held);
    // Past the exempt cap a column mate is shed too, so the column cannot pile onto C.
    let cap = racer_core::read::budget::hot_page_exempt_bodies(hot);
    let held = server.hold_streaming(&page_id(shed_page), cap - 1);
    assert_eq!(ask(shed_page), !mate);
    let served = served + usize::from(mate) + 2;
    assert_eq!(calls.get(), served);
    drop(held);
    let _held = server.hold_streaming(&page_id(shed_page), cap);
    assert!(ask(shed_page));
    assert_eq!(calls.get(), served);
}
