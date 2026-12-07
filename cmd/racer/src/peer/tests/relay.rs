use super::*;
use crate::http::Codec;
use crate::http::ConnectionLease;
use crate::http::HttpIo;
use crate::http::HttpPool;
use crate::model::ExpiresAt;
use crate::model::ObjectMetadata;
use crate::model::PageEnvelope;
use crate::peer::protocol as connection;
use crate::runtime::Reactor;
use crate::topology::LinkHealth;
use crate::topology::Member;
use crate::topology::Membership;
use crate::topology::Paths;
use http1::connection::BufferRange;
use racer_crypto::{TAG_LEN, open, seal};
use racer_io::ring::IoBuffer;
use racer_wire::control::CacheId;
use std::cell::Cell;
use std::net::TcpListener;
use std::net::TcpStream;
use std::task::Context;
use std::task::Poll;

mod materialized_pairing {
    //! Distinct bodies make cross-exchange substitution visible across relay reuse.
    use super::*;
    use crate::error::Result;
    use crate::memory::CiphertextPage;
    use std::net::Shutdown;

    pub(super) async fn until(condition: impl Fn() -> bool) {
        std::future::poll_fn(|cx| {
            if condition() {
                Poll::Ready(())
            } else {
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        })
        .await;
    }

    // Include a body prefix with the signed head, then use non-power-of-two body
    // fragments. Both the head read-ahead and ordinary body receive paths participate.
    pub(super) async fn prefix(
        io: &HttpIo,
        mut conn: ConnectionLease,
        response: protocol::SignedResponse,
        page: &CiphertextPage,
        scope: &RequestScope,
    ) -> Result<ConnectionLease> {
        let head = encode_envelope(&response.authentication, true, page.bytes().len())?;
        let head = conn.state_mut().session.as_mut().unwrap().sign(head)?;
        let mut encoded = Codec::new(protocol::MAX_ENVELOPE_HEAD).encode_head(&head)?;
        encoded.extend_from_slice(&page.bytes()[..173]);
        for chunk in encoded.chunks(997) {
            let mut buffer = io.buffer(chunk.len())?;
            buffer.bytes_mut()?.copy_from_slice(chunk);
            let mut offset = 0;
            while offset < chunk.len() {
                let done = io
                    .reactor()
                    .send(
                        conn.socket(),
                        BufferRange::new::<Error>(buffer, offset..chunk.len())?,
                        conn,
                        scope,
                    )
                    .await?;
                assert!(done.bytes > 0);
                offset += done.bytes;
                buffer = done.buffer.into_inner();
                conn = done.lease;
            }
        }
        conn.set_framing(
            conn.receive_remaining(),
            Some((page.bytes().len() - 173) as u64),
            false,
        );
        Ok(conn)
    }

    #[test]
    fn materialized_pairing_survives_concurrent_short_reads_cancel_and_pool_reuse() {
        let env = racer_io::Env::host();
        let RelayFixture {
            signers,
            admissions,
            reactors,
            ios,
            listener,
            requester_socket,
            relay_socket,
            pool,
            server,
            scope,
            mut metadata,
            ..
        } = RelayFixture::with_pool_limit(&env, 2);
        metadata.length = 3 * crate::model::PAGE_BYTES;
        metadata.expires_at = ExpiresAt::test_time(
            std::time::UNIX_EPOCH
                + Duration::from_secs(
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_secs()
                        + 60,
                ),
        );
        let plaintexts: Vec<Vec<u8>> = (0..3)
            .map(|page| {
                (0..crate::model::PAGE_BYTES as usize)
                    .map(|offset| ((offset + page * 73) % 251) as u8)
                    .collect()
            })
            .collect();
        let pages: Vec<_> = plaintexts
            .iter()
            .enumerate()
            .map(|(number, plaintext)| {
                let nonce = Nonce([number as u8 + 21; 24]);
                let body = seal_fixture(&nonce.0, plaintext);
                BufferPool::new(admissions[2].clone())
                    .ciphertext(
                        admissions[2]
                            .reserve(
                                Some(&CacheId(CACHE.into())),
                                ResourceClass::Ciphertext,
                                body.len(),
                            )
                            .unwrap(),
                        PageEnvelope {
                            page_size: racer_wire::object::PageSize::DEFAULT,
                            cipher: crate::model::PageCipher::Xaes256Gcm,
                            page: PageId {
                                version: metadata.version.clone(),
                                number: PageNumber(number as u64),
                            },
                            key_id: KeyId([1; 16]),
                            nonce,
                            plaintext_length: plaintext.len() as u32,
                            ciphertext_length: body.len() as u32,
                        },
                        body,
                    )
                    .unwrap()
            })
            .collect();
        for left in 0..3 {
            for right in 0..left {
                assert_eq!(pages[left].bytes().len(), pages[right].bytes().len());
                assert_ne!(pages[left].bytes(), pages[right].bytes());
                assert!(
                    open_fixture(&pages[left].envelope().nonce.0, pages[right].bytes()).is_err()
                );
            }
        }

        let ingress = TcpListener::bind("127.0.0.1:0").unwrap();
        let healthy_socket = TcpStream::connect(ingress.local_addr().unwrap()).unwrap();
        let (healthy_relay, _) = ingress.accept().unwrap();
        let accepted = Cell::new(0);
        let prefixes = Cell::new(0);
        let canceled = Cell::new(false);
        let downstream_closed = Cell::new(false);
        let healthy_first = Cell::new(false);
        let overlapped = Cell::new(false);
        let listener: Rc<racer_io::ring::Descriptor> = Rc::new(listener.into());
        let destination = |listener: Rc<racer_io::ring::Descriptor>| async {
            let fd = reactors[2].accept(listener, &scope).await?;
            accepted.set(accepted.get() + 1);
            let conn = crate::http::from_accepted(fd, &admissions[2])?;
            let mut conn = connection::accept(&ios[2], conn, signers[2].clone(), &scope).await?;
            let auth = Forwarding::new(signers[2].clone());
            let mut previous = None;
            loop {
                let received = ios[2].receive_head(conn, &scope).await?;
                let (head, length) = decode_envelope(
                    received.value,
                    false,
                    crate::peer::protocol::chains(&received.connection)?,
                )?;
                assert_eq!(length, 0);
                let request = auth.verify_request(codec(&admissions[2]).request(head, &scope)?)?;
                let protocol::Operation::Page { page, .. } = &request.request().operation else {
                    panic!("page request required")
                };
                let number = page.number.0 as usize;
                if let Some(previous) = previous {
                    assert_eq!(
                        (previous, number),
                        (1, 2),
                        "only the healthy socket may be reused"
                    );
                    assert!(canceled.get() && downstream_closed.get());
                } else {
                    assert!(number < 2, "third page must reuse an existing connection");
                }
                let response = auth.sign_response(
                    request.binding(),
                    PeerResponse::Page {
                        metadata: metadata.clone(),
                        ciphertext: pages[number].clone(),
                    },
                )?;
                conn = prefix(
                    &ios[2],
                    received.connection,
                    response,
                    &pages[number],
                    &scope,
                )
                .await?;
                if number < 2 {
                    prefixes.set(prefixes.get() + 1);
                    until(|| overlapped.get()).await;
                }
                if number == 0 {
                    // Never send the suffix. Upstream FIN must cancel the materialized
                    // receive and close this dirty pooled connection, not recycle it.
                    let done = reactors[2]
                        .recv(conn.socket(), ios[2].buffer(1)?, conn, &scope)
                        .await?;
                    assert_eq!(done.bytes, 0, "canceled downstream socket must close");
                    drop(done);
                    downstream_closed.set(true);
                    return Ok::<_, Error>(());
                }
                for start in (173..pages[number].bytes().len()).step_by(65521) {
                    conn = ios[2]
                        .write_body_range(
                            conn,
                            pages[number].clone(),
                            start..(start + 65521).min(pages[number].bytes().len()),
                            &scope,
                        )
                        .await?
                        .lease;
                }
                conn.finish_exchange()?;
                if number == 2 {
                    return Ok(());
                }
                previous = Some(number);
            }
        };
        let canceled_relay = async {
            let conn = crate::http::from_accepted(relay_socket.into(), &admissions[1])?;
            assert!(matches!(
                server.serve_connection(conn, &scope).await,
                Err(Error::Canceled)
            ));
            canceled.set(true);
            Ok::<_, Error>(())
        };
        let healthy_relay = async {
            let mut conn = crate::http::from_accepted(healthy_relay.into(), &admissions[1])?;
            for _ in 0..2 {
                conn = server.serve_connection(conn, &scope).await?;
                assert!(conn.is_reusable());
            }
            Ok::<_, Error>(())
        };
        let signed_request = |number: usize| {
            let mut request = request(&env, &admissions[0], number as u8 + 1);
            request.operation = protocol::Operation::Page {
                page: pages[number].envelope().page.clone(),
                mode: protocol::FetchMode::CopyOnly,
            };
            Forwarding::new(signers[0].clone()).sign_request_to(request, signers[1].node())
        };
        let canceled_client = async {
            let shutdown = requester_socket.try_clone().unwrap();
            let conn = crate::http::from_accepted(requester_socket.into(), &admissions[0])?;
            let conn =
                connection::connect(&ios[0], conn, signers[0].clone(), signers[1].node(), &scope)
                    .await?;
            let (signed, _) = signed_request(0)?;
            let conn = ios[0]
                .send_head(
                    conn,
                    encode_envelope(&signed.authentication, false, 0)?,
                    &scope,
                )
                .await?
                .connection;
            until(|| healthy_first.get()).await;
            assert!(overlapped.get());
            shutdown.shutdown(Shutdown::Write).unwrap();
            let done = reactors[0]
                .recv(conn.socket(), ios[0].buffer(1)?, conn, &scope)
                .await?;
            assert_eq!(
                done.bytes, 0,
                "materialized relay must not publish a partial success head"
            );
            Ok::<_, Error>(())
        };
        let healthy_client = async {
            let conn = crate::http::from_accepted(healthy_socket.into(), &admissions[0])?;
            let mut conn =
                connection::connect(&ios[0], conn, signers[0].clone(), signers[1].node(), &scope)
                    .await?;
            for number in [1, 2] {
                if number == 2 {
                    until(|| canceled.get() && downstream_closed.get()).await;
                }
                let (signed, binding) = signed_request(number)?;
                let received = ios[0]
                    .exchange_head(
                        conn,
                        encode_envelope(&signed.authentication, false, 0)?,
                        &scope,
                    )
                    .await?;
                let (head, length) = decode_envelope(
                    received.value,
                    true,
                    crate::peer::protocol::chains(&received.connection)?,
                )?;
                assert_eq!(head.hops.len(), 1);
                assert_eq!(length, pages[number].bytes().len());
                conn = received.connection;
                let mut bytes = Vec::with_capacity(length);
                while bytes.len() < length {
                    let done = ios[0]
                        .read_body(conn, ios[0].buffer(32749)?, &scope)
                        .await?;
                    assert!(done.bytes > 0);
                    bytes.extend_from_slice(&done.buffer.bytes()?[..done.bytes]);
                    conn = done.lease;
                }
                let response = codec(&admissions[0]).response(head, bytes, &scope)?;
                let response =
                    Forwarding::new(signers[0].clone()).verify_response(response, &binding)?;
                let PeerResponse::Page {
                    ciphertext,
                    metadata: actual,
                } = response.response()
                else {
                    panic!("page response required")
                };
                assert_eq!(actual, &metadata);
                assert_eq!(ciphertext.envelope(), pages[number].envelope());
                assert_eq!(
                    ciphertext.bytes(),
                    pages[number].bytes(),
                    "body must match this signed envelope, not another equal-length page"
                );
                assert_eq!(
                    open_fixture(&ciphertext.envelope().nonce.0, ciphertext.bytes()).unwrap(),
                    plaintexts[number]
                );
                conn.finish_exchange()?;
                healthy_first.set(true);
            }
            Ok::<_, Error>(())
        };
        drive(
            &reactors,
            async {
                futures::try_join!(
                    destination(listener.clone()),
                    destination(listener.clone()),
                    canceled_relay,
                    healthy_relay,
                    canceled_client,
                    healthy_client
                )
            },
            || {
                if prefixes.get() == 2
                    && admissions[1].used(ResourceClass::Ciphertext)
                        == 2 * pages[0]
                            .bytes()
                            .len()
                            .next_multiple_of(page_alloc::buf::GRANULE)
                {
                    overlapped.set(true);
                }
            },
        )
        .unwrap();
        assert!(overlapped.get() && canceled.get() && downstream_closed.get());
        assert_eq!(
            accepted.get(),
            2,
            "third exchange must reuse the healthy downstream socket"
        );
        pool.close();
        for reactor in &reactors {
            drive(&reactors, reactor.drain(), || ()).unwrap();
        }
        for admission in &admissions {
            assert_eq!(admission.used(ResourceClass::Connection), 0);
        }
        assert_eq!(admissions[1].used(ResourceClass::Relay), 0);
    }
}
// These relay fixtures intentionally use empty AAD, not page AAD.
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

fn open_fixture(
    nonce: &[u8; 24],
    sealed: &[u8],
) -> std::result::Result<Vec<u8>, racer_crypto::Error> {
    let mut output = vec![0; sealed.len().saturating_sub(TAG_LEN)];
    open(
        &crate::test_support::test_vector([7; 32]),
        nonce,
        &[],
        sealed,
        &mut output,
    )?;
    Ok(output)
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

struct RelayFixture {
    signers: Vec<Rc<Signatures>>,
    admissions: Vec<Rc<flow_control::Quotas<AdmissionPolicy>>>,
    reactors: Vec<Rc<Reactor>>,
    ios: Vec<Rc<HttpIo>>,
    listener: TcpListener,
    requester_socket: TcpStream,
    relay_socket: TcpStream,
    pool: Rc<HttpPool>,
    server: server::PeerServer,
    scope: RequestScope,
    plaintext: Vec<u8>,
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
    let f = RelayFixture::new(&env);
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
        let f = RelayFixture::new(&env);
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
        local.operation = protocol::Operation::Bootstrap {
            object: f.metadata.version.object.clone(),
            mode: protocol::FetchMode::CopyOnly,
        };
        let (signed, _) = a.sign_request_to(local, f.signers[1].node()).unwrap();
        let admitted = b.verify_request(signed).unwrap();
        let mut page = f.page.clone();
        page.provenance = Some(crate::telemetry::PeerProvenance {
            request: f.scope.request,
            attempt: crate::model::AttemptId([9; 16]),
            supplier: C.as_bytes().try_into().unwrap(),
            remote: C.as_bytes().try_into().unwrap(),
        });
        let response = b
            .sign_response(
                admitted.binding(),
                PeerResponse::Bootstrap {
                    metadata: f.metadata.clone(),
                    page_zero: Some(page),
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

impl RelayFixture {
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
        let paths = Rc::new(Paths::new(
            Rc::new(LinkHealth::on(env.ctx.clock.clone())),
            4,
        ));
        let requester = Rc::new(Requester::new(
            paths.clone(),
            auth.clone(),
            transfers.clone(),
            network.clone(),
        ));
        let relay = Rc::new(Relay::new(
            paths,
            auth.clone(),
            requester,
            admissions[1].clone(),
            network.clone(),
        ));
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
            listener,
            requester_socket,
            relay_socket,
            pool,
            server,
            scope,
            plaintext,
            body,
            metadata,
            page,
        }
    }

    /// Relay `rounds` fragmented full pages over one kept-alive downstream connection.
    fn run(self, env: &racer_io::Env, rounds: usize) {
        let Self {
            signers,
            admissions,
            reactors,
            ios,
            listener,
            requester_socket,
            relay_socket,
            pool,
            server,
            scope,
            plaintext,
            body,
            metadata,
            page,
        } = self;
        let accepted = Cell::new(0);
        let destination = async {
            let fd = reactors[2].accept(Rc::new(listener.into()), &scope).await?;
            accepted.set(accepted.get() + 1);
            let conn = crate::http::from_accepted(fd, &admissions[2])?;
            let mut conn = connection::accept(&ios[2], conn, signers[2].clone(), &scope).await?;
            for _ in 0..rounds {
                let received = ios[2].receive_head(conn, &scope).await?;
                let (head, length) = decode_envelope(
                    received.value,
                    false,
                    crate::peer::protocol::chains(&received.connection)?,
                )?;
                assert_eq!(length, 0);
                let request = codec(&admissions[2]).request(head, &scope)?;
                let auth = Forwarding::new(signers[2].clone());
                let request = auth.verify_request(request)?;
                assert_eq!(
                    request.request().route.visited,
                    vec![NodeId(A.into()), NodeId(B.into())]
                );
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
                let response = match request.request().operation {
                    protocol::Operation::Bootstrap { .. } => PeerResponse::Bootstrap {
                        metadata: metadata.clone(),
                        page_zero: Some(page.clone()),
                    },
                    _ => PeerResponse::Page {
                        metadata: metadata.clone(),
                        ciphertext: page.clone(),
                    },
                };
                let response = auth.sign_response(request.binding(), response)?;
                conn = received.connection;
                conn = materialized_pairing::prefix(&ios[2], conn, response, &page, &scope).await?;
                for start in (173..body.len()).step_by(65521) {
                    conn = ios[2]
                        .write_body_range(
                            conn,
                            page.clone(),
                            start..(start + 65521).min(body.len()),
                            &scope,
                        )
                        .await?
                        .lease;
                }
                conn.finish_exchange()?;
            }
            Ok::<_, Error>(())
        };
        let relay = async {
            let mut conn = crate::http::from_accepted(relay_socket.into(), &admissions[1])?;
            for _ in 0..rounds {
                conn = server.serve_connection(conn, &scope).await?;
                assert!(conn.is_reusable());
            }
            Ok::<_, Error>(())
        };
        let client = async {
            let conn = crate::http::from_accepted(requester_socket.into(), &admissions[0])?;
            let mut conn =
                connection::connect(&ios[0], conn, signers[0].clone(), signers[1].node(), &scope)
                    .await?;
            for i in 0..rounds {
                let mut request = request(env, &admissions[0], i as u8);
                request.operation = if i % 2 == 0 {
                    protocol::Operation::Bootstrap {
                        object: metadata.version.object.clone(),
                        mode: protocol::FetchMode::CopyOnly,
                    }
                } else {
                    protocol::Operation::Page {
                        page: page.envelope().page.clone(),
                        mode: protocol::FetchMode::CopyOnly,
                    }
                };
                let auth = Forwarding::new(signers[0].clone());
                let (signed, binding) = auth.sign_request_to(request, signers[1].node())?;
                let received = ios[0]
                    .exchange_head(
                        conn,
                        encode_envelope(&signed.authentication, false, 0)?,
                        &scope,
                    )
                    .await?;
                let (head, length) = decode_envelope(
                    received.value,
                    true,
                    crate::peer::protocol::chains(&received.connection)?,
                )?;
                assert_eq!(head.hops.len(), 1);
                assert_eq!(length, body.len());
                conn = received.connection;
                let mut bytes = Vec::with_capacity(length);
                while bytes.len() < length {
                    let buffer = ios[0].buffer(32749)?;
                    let done = ios[0].read_body(conn, buffer, &scope).await?;
                    bytes.extend_from_slice(&done.buffer.bytes()?[..done.bytes]);
                    conn = done.lease;
                    let start = Instant::now();
                    std::future::poll_fn(|cx| {
                        if start.elapsed() >= Duration::from_micros(50) {
                            Poll::Ready(())
                        } else {
                            cx.waker().wake_by_ref();
                            Poll::Pending
                        }
                    })
                    .await;
                }
                assert_eq!(bytes, body);
                let response = codec(&admissions[0]).response(head, bytes, &scope)?;
                let response = auth.verify_response(response, &binding)?;
                let ciphertext = match response.response() {
                    PeerResponse::Page { ciphertext, .. }
                    | PeerResponse::Bootstrap {
                        page_zero: Some(ciphertext),
                        ..
                    } => ciphertext,
                    _ => panic!("page required"),
                };
                assert_eq!(
                    open_fixture(
                        &crate::test_support::test_vector([8; 24]),
                        ciphertext.bytes()
                    )
                    .unwrap(),
                    plaintext
                );
                conn.finish_exchange()?;
            }
            Ok::<_, Error>(())
        };
        drive(
            &reactors,
            async { futures::try_join!(destination, relay, client) },
            || (),
        )
        .unwrap();
        assert_eq!(
            accepted.get(),
            1,
            "keepalive must reuse downstream connection"
        );
        pool.close();
        for r in &reactors {
            drive(&reactors, r.drain(), || ()).unwrap();
        }
        assert_eq!(admissions[1].used(ResourceClass::Connection), 0);
        assert_eq!(admissions[1].used(ResourceClass::Relay), 0);
    }
}
#[test]
fn signed_materialized_full_page_bootstrap_and_page_keepalive() {
    let env = racer_io::Env::host();
    RelayFixture::new(&env).run(&env, 2);
}
/// Per-operation cost of the peer request crypto path, the source of racer-dst's `[crypto]`
/// `sign_ns` / `verify_ns` constants (`dst/costs.toml`). Run with
/// `cargo test --release -p racer --lib peer_crypto_cost_benchmark -- --ignored --nocapture`.
#[test]
#[ignore = "release-only peer sign/verify cost benchmark; run explicitly"]
fn peer_crypto_cost_benchmark() {
    use std::hint::black_box;
    let env = racer_io::Env::host();
    #[allow(clippy::assertions_on_constants)]
    {
        assert!(!cfg!(debug_assertions), "run with --release");
    }
    let signers = signers(&env);
    let a = Forwarding::new(signers[0].clone());
    let b = Forwarding::new(signers[1].clone());
    let c = Forwarding::new(signers[2].clone());
    let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
        crate::test_support::cluster::config(false).limits,
    )));
    const ITERATIONS: u32 = 400;
    let mut totals = [Duration::ZERO; 5];
    for _ in 0..ITERATIONS {
        let local = request(&env, &admission, 1);
        let start = Instant::now();
        let (signed, _) = a.sign_request_to(local, signers[1].node()).unwrap();
        let t1 = Instant::now();
        let verified = b.verify_request(signed).unwrap();
        let t2 = Instant::now();
        let mut budget = verified.request().route.clone();
        budget.visited.push(signers[1].node().clone());
        budget.remaining_links -= 1;
        let t3 = Instant::now();
        let outbound = b
            .append_request(verified, signers[2].node(), budget)
            .unwrap();
        let t4 = Instant::now();
        let verified = c.verify_request(outbound).unwrap();
        let t5 = Instant::now();
        black_box(
            c.sign_response(verified.binding(), PeerResponse::Miss)
                .unwrap(),
        );
        let t6 = Instant::now();
        totals[0] += t1 - start;
        totals[1] += t2 - t1;
        totals[2] += t4 - t3;
        totals[3] += t5 - t4;
        totals[4] += t6 - t5;
    }
    for (name, total) in [
        "sign_direct",
        "verify_direct",
        "sign_relayed",
        "verify_relayed",
        "sign_response",
    ]
    .into_iter()
    .zip(totals)
    {
        eprintln!(
            "peer_crypto op={name} us_per_op={:.1}",
            total.as_secs_f64() * 1e6 / f64::from(ITERATIONS)
        );
    }
}
