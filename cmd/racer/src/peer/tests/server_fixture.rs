use super::*;
use crate::http::Codec;
use crate::http::HttpIo;
use crate::model::ExpiresAt;
use crate::model::ObjectMetadata;
use crate::model::PageEnvelope;
use crate::runtime::Reactor;
use crate::topology::Member;
use crate::topology::Membership;
use peer_wire as connection;
use racer_crypto::{TAG_LEN, seal};
use racer_wire::control::CacheId;
use std::net::TcpListener;
use std::net::TcpStream;
use std::task::Context;
use std::task::Poll;
fn seal_fixture(nonce: &[u8; 24], plaintext: &[u8]) -> Vec<u8> {
    let mut output = vec![0; plaintext.len() + TAG_LEN];
    seal(
        &crate::test_support::test_vector([7; 32]),
        nonce,
        &[],
        plaintext,
        &mut output,
    )
    .unwrap();
    output
}

struct Never;
impl server::LocalPageService for Never {
    fn serve_peer<'a>(
        &'a self,
        _: crate::peer::forwarding::VerifiedRequest,
        _: std::sync::Arc<crate::topology::Membership>,
        _: &'a RequestScope,
    ) -> crate::error::Operation<'a, PeerResponse> {
        Box::pin(async { panic!("relay must not acquire or decrypt") })
    }
}
fn drive<T>(
    reactors: &[Rc<Reactor>],
    work: impl std::future::Future<Output = T>,
    inspect: impl Fn(),
) -> T {
    let mut work = std::pin::pin!(work);
    // A hang detector, not a throughput bound: it trips only after reactors
    // make no progress for the whole window, so a starved host cannot fail it.
    let mut deadline = Instant::now() + Duration::from_secs(25);
    loop {
        if let Poll::Ready(result) = work
            .as_mut()
            .poll(&mut Context::from_waker(futures::task::noop_waker_ref()))
        {
            return result;
        }
        inspect();
        assert!(Instant::now() < deadline, "relay watchdog");
        let mut progress = 0;
        for r in reactors {
            progress += r.poll_budgeted(128).unwrap();
        }
        if progress == 0 {
            std::thread::yield_now();
        } else {
            deadline = Instant::now() + Duration::from_secs(25);
        }
    }
}

struct ServerFixture {
    signers: Vec<Rc<Signatures>>,
    admissions: Vec<Rc<flow_control::Quotas<AdmissionPolicy>>>,
    reactors: Vec<Rc<Reactor>>,
    ios: Vec<Rc<HttpIo>>,
    _listener: TcpListener,
    requester_socket: TcpStream,
    relay_socket: TcpStream,
    server: server::PeerServer,
    scope: RequestScope,
    body: Vec<u8>,
    metadata: ObjectMetadata,
    page: crate::memory::CiphertextPage,
}

/// A page body counts toward the
/// hot-page shed whichever transport writes it. `send_native` (RDMA) used to
/// bypass the count that only `send_http_response` took, so an owner serving
/// mostly over native transfers shed less. Both paths now take the same
/// `page_streaming` guard, which counts a non-empty page body until dropped
/// and nothing for any other response.
#[test]
fn page_bodies_count_toward_the_hot_page_shed_on_every_transport() {
    let env = racer_io::Env::host();
    let f = ServerFixture::new(&env);
    let id = f.page.envelope().page.clone();
    let page = PeerResponse::Page {
        metadata: f.metadata.clone(),
        ciphertext: f.page.clone(),
    };
    assert_eq!(f.server.streaming(&id), (0, 0));
    let first = f.server.page_streaming(&page);
    let second = f.server.page_streaming(&page);
    assert!(first.is_some() && second.is_some());
    assert_eq!(f.server.streaming(&id), (2, 2));
    drop(first);
    assert_eq!(f.server.streaming(&id), (1, 1));
    drop(second);
    assert_eq!(f.server.streaming(&id), (0, 0));
    assert!(f.server.page_streaming(&PeerResponse::Overloaded).is_none());
    assert!(
        f.server
            .page_streaming(&PeerResponse::StaleMembership)
            .is_none()
    );
    assert_eq!(f.server.streaming(&id), (0, 0));
}

#[test]
fn send_tag_http_success_failure_drop_do_not_wait_for_crypto() {
    use crate::security::CryptoClient;
    use crate::security::PageCrypto;
    use crate::security::pair;
    use crate::telemetry::Pair;
    use crate::telemetry::Samples;
    let env = racer_io::Env::host();
    for mode in ["success", "failure", "drop"] {
        let f = ServerFixture::new(&env);
        let (_, ids) = identities(&env);
        let (io, _engine) = pair(
            crate::model::WorkerId(0),
            1,
            std::num::NonZeroUsize::new(1).unwrap(),
        );
        let crypto = Rc::new(PageCrypto::new(
            ids[1].0.clone(),
            Rc::new(CryptoClient::new(io)),
            crate::memory::fixture_buffer_pool(),
        ));
        let samples = Samples::default();
        let server = f.server.with_send_tag(
            Some(Pair {
                sender: NodeId(B.into()),
                receiver: NodeId(A.into()),
            }),
            samples.clone(),
            crypto,
        );
        let client_conn =
            crate::http::from_accepted(f.requester_socket.into(), &f.admissions[0]).unwrap();
        let server_conn =
            crate::http::from_accepted(f.relay_socket.into(), &f.admissions[1]).unwrap();
        let (client_conn, mut server_conn) = drive(
            &f.reactors,
            async {
                futures::try_join!(
                    connection::connect(
                        &f.ios[0],
                        client_conn,
                        f.signers[0].clone(),
                        f.signers[1].node(),
                        &f.scope
                    ),
                    connection::accept(&f.ios[1], server_conn, f.signers[1].clone(), &f.scope)
                )
            },
            || {},
        )
        .unwrap();
        // This test invokes the response sender directly after the handshake,
        // bypassing receive_head's completed bodyless-request framing.
        server_conn.set_framing(Some(0), server_conn.send_remaining(), false);
        let a = Forwarding::new(f.signers[0].clone());
        let b = Forwarding::new(f.signers[1].clone());
        let mut local = request(&env, &f.admissions[0], 9);
        local.route.destination = NodeId(B.into());
        local.operation = protocol::Operation::Page {
            page: f.page.envelope().page.clone(),
            mode: protocol::FetchMode::CopyOnly,
        };
        let (signed, _) = a.authenticate_request(local).unwrap();
        let admitted = b.verify_request(signed).unwrap();
        let mut page = f.page.clone();
        page.provenance = Some(crate::telemetry::PeerProvenance {
            request: f.scope.request,
            attempt: crate::model::AttemptId([9; 16]),
            supplier: C.as_bytes().try_into().unwrap(),
            remote: C.as_bytes().try_into().unwrap(),
        });
        let response = b
            .authenticate_response(
                admitted.binding(),
                PeerResponse::Page {
                    metadata: f.metadata.clone(),
                    ciphertext: page,
                },
            )
            .unwrap();
        if mode == "failure" {
            f.scope.cancel().unwrap();
            assert!(
                drive(
                    &f.reactors,
                    server.send_http_response(server_conn, &response, &f.scope),
                    || {}
                )
                .is_err()
            );
            drop(client_conn);
        } else if mode == "drop" {
            let mut send = Box::pin(server.send_http_response(server_conn, &response, &f.scope));
            assert!(
                send.as_mut()
                    .poll(&mut Context::from_waker(futures::task::noop_waker_ref()))
                    .is_pending()
            );
            drop(send);
            drop(client_conn);
        } else {
            let receive = async {
                let received = f.ios[0].receive_head(client_conn, &f.scope).await?;
                let mut conn = received.connection;
                let mut count = 0;
                while count < f.body.len() {
                    let done = f.ios[0]
                        .read_body(conn, f.ios[0].buffer(65536)?, &f.scope)
                        .await?;
                    count += done.bytes;
                    conn = done.lease;
                }
                Ok::<_, Error>(conn)
            };
            drive(
                &f.reactors,
                async {
                    futures::try_join!(
                        server.send_http_response(server_conn, &response, &f.scope),
                        receive
                    )
                },
                || {},
            )
            .unwrap();
        }
        // Deliberately never drive crypto or the diagnostic queue during send.
        let mut text = String::new();
        samples.write(&mut text).unwrap();
        assert!(
            text.contains(match mode {
                "success" => "send=completed",
                "failure" => "send=failed",
                _ => "send=abandoned",
            }),
            "{text}"
        );
        assert!(text.contains("status=pending"));
    }
}

impl ServerFixture {
    fn new(env: &racer_io::Env) -> Self {
        Self::with_pool_limit(env, 1)
    }

    fn with_pool_limit(env: &racer_io::Env, limit: usize) -> Self {
        let signers = signers(env);
        let admissions: Vec<_> = (0..3)
            .map(|_| {
                Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
                    crate::test_support::cluster::config(false).limits,
                )))
            })
            .collect();
        let reactors: Vec<_> = admissions
            .iter()
            .map(|a| Rc::new(Reactor::new(a.clone(), env)))
            .collect();
        let ios: Vec<_> = reactors
            .iter()
            .zip(&admissions)
            .map(|(r, a)| {
                Rc::new(crate::http::new_io(
                    r.clone(),
                    Codec::new(protocol::MAX_ENVELOPE_HEAD),
                    a.clone(),
                    crate::model::PAGE_BYTES + 16,
                ))
            })
            .collect();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let dst_address = listener.local_addr().unwrap();
        let ingress = TcpListener::bind("127.0.0.1:0").unwrap();
        let requester_socket = TcpStream::connect(ingress.local_addr().unwrap()).unwrap();
        let (relay_socket, _) = ingress.accept().unwrap();
        let membership = Arc::new(
            Membership::validate(
                MembershipVersion(1),
                [A, B, C]
                    .iter()
                    .enumerate()
                    .map(|(i, n)| Member {
                        node: NodeId((*n).into()),
                        shares: std::num::NonZeroU32::new(1).unwrap(),
                        peer_endpoint: if i == 2 {
                            dst_address.to_string()
                        } else {
                            format!("127.0.0.1:{}", 8000 + i)
                        },
                        rails: vec![],
                        site: String::new(),
                    })
                    .collect(),
            )
            .unwrap(),
        );
        let network = Rc::new(
            PeerNetwork::new(
                NodeId(B.into()),
                crate::test_support::published_membership(membership),
                racer_io::Clock::host(),
            )
            .unwrap(),
        );
        let auth = Rc::new(Forwarding::new(signers[1].clone()));
        let pool = Rc::new(crate::http::new_pool(
            reactors[1].clone(),
            admissions[1].clone(),
            limit,
        ));
        let transfers = Rc::new(transport::Transfers::new(
            pool.clone(),
            ios[1].clone(),
            admissions[1].clone(),
            Rc::new(codec(&admissions[1])),
            signers[1].clone(),
        ));
        let relay = network.clone();
        let server = server::PeerServer::for_test(
            ios[1].clone(),
            auth,
            admissions[1].clone(),
            Rc::new(Never),
            relay,
            Rc::new(codec(&admissions[1])),
            signers[1].clone(),
        )
        .with_transfers(transfers);
        let scope = RequestScope::with_clock(
            RequestId([1; 16]),
            env.ctx.now() + Duration::from_secs(25),
            env.ctx.clock.clone(),
        )
        .unwrap();
        let plaintext: Vec<_> = (0..crate::model::PAGE_BYTES as usize)
            .map(|i| (i % 251) as u8)
            .collect();
        let body = seal_fixture(&crate::test_support::test_vector([8; 24]), &plaintext);
        assert_eq!(body.len(), 16 * 1024 * 1024 + 16);
        let metadata = ObjectMetadata {
            content_type: None,
            version: ObjectVersion {
                object: ObjectId {
                    cache: CacheId(CACHE.into()),
                    key: CacheKey([3; 32]),
                },
                etag: StrongEtag::test_value("v1"),
            },
            length: plaintext.len() as u64,
            expires_at: ExpiresAt::test_time(
                std::time::SystemTime::now() + Duration::from_secs(60),
            ),
        };
        let envelope = PageEnvelope {
            page_size: racer_wire::object::PageSize::DEFAULT,
            cipher: crate::model::PageCipher::Xaes256Gcm,
            page: PageId {
                version: metadata.version.clone(),
                number: PageNumber(0),
            },
            key_id: KeyId([1; 16]),
            nonce: Nonce([8; 24]),
            plaintext_length: plaintext.len() as u32,
            ciphertext_length: body.len() as u32,
        };
        let page = BufferPool::new(admissions[2].clone())
            .ciphertext(
                admissions[2]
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
        Self {
            signers,
            admissions,
            reactors,
            ios,
            _listener: listener,
            requester_socket,
            relay_socket,
            server,
            scope,
            body,
            metadata,
            page,
        }
    }
}
