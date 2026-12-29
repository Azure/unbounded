use super::*;
use crate::http::Codec;
use crate::model::ExpiresAt;
use crate::model::ObjectMetadata;
use crate::model::PageEnvelope;
use crate::runtime::Reactor;
use crate::topology::Member;
use crate::topology::Membership;
use racer_crypto::{TAG_LEN, seal};
use racer_wire::control::CacheId;
use std::net::TcpListener;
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
struct ServerFixture {
    server: server::PeerServer,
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
            server,
            metadata,
            page,
        }
    }
}
