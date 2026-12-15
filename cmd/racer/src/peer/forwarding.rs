//! Build and verify the proofs of one direct exchange and bind each response
//! to the exact request it answers. The carrying session MAC authenticates
//! them; verification checks their attribution and logical fields.
//!
//! ```no_run
//! use racer::{
//!     error::Result,
//!     peer::{server::LocalPageService, protocol::PeerRequest},
//!     runtime::RequestScope,
//!     peer::forwarding::{Forwarding, VerifiedResponse},
//!     topology::Membership,
//! };
//!
//! async fn round_trip(
//!     requester: &Forwarding,
//!     destination: &Forwarding,
//!     local: &dyn LocalPageService,
//!     request: PeerRequest,
//!     membership: std::sync::Arc<Membership>,
//!     scope: &RequestScope,
//! ) -> Result<VerifiedResponse> {
//!     let (outbound, outstanding) = requester.authenticate_request(request)?;
//!     let admitted = destination.verify_request(outbound)?;
//!     let reply_binding = admitted.binding().clone();
//!     let unsigned = local.serve_peer(admitted, membership, scope).await?;
//!     let response = destination.authenticate_response(&reply_binding, unsigned)?;
//!     requester.verify_response(response, &outstanding)
//! }
//! ```
use crate::error::Error;
use crate::error::Result;
use crate::peer::protocol;
use crate::peer::protocol::AuthenticatedHead;
use crate::peer::protocol::AuthenticatedRequest;
use crate::peer::protocol::AuthenticatedResponse;
use crate::peer::protocol::PeerRequest;
use crate::peer::protocol::PeerResponse;
use crate::peer::protocol::Signatures;
use crate::peer::protocol::push;
use crate::topology::RouteBudget;
use http1::MessageHead;
use http1::StartLine;
use peer_wire::Peer;
use peer_wire::decode_binary;
use peer_wire::decode_nodes;
use peer_wire::field;
use peer_wire::node_field;
use peer_wire::number;
use peer_wire::proof_digest;
use peer_wire::receiver;
#[cfg(test)]
use racer_wire::control::CacheId;
#[cfg(test)]
use racer_wire::control::MembershipVersion;
use racer_wire::control::NodeId;
use std::rc::Rc;
use std::sync::Arc;

pub struct Forwarding {
    signatures: Rc<Signatures>,
}

pub use peer_wire::ForwardedHead;

/// Opaque outstanding-request context, minted only by request signing or ingress
/// verification. Retains the exact original proof, not just a request ID.
/// Cloning retains ownership for response signing after local service consumes the
/// request. No credentials are decoded or decrypted here.
///
/// ```compile_fail
/// use racer::peer::forwarding::RequestBinding;
/// fn fabricate_binding() -> RequestBinding {
///     RequestBinding { original: todo!() }
/// }
/// ```
#[derive(Clone)]
pub struct RequestBinding {
    original: Arc<AuthenticatedHead>,
    /// The requester, then the responder.
    path: [NodeId; 2],
    deadline: u64,
}
impl RequestBinding {
    pub(crate) fn retained_proof(&self, clock: &racer_io::Clock) -> Result<&AuthenticatedHead> {
        check_request_deadline(self, clock)?;
        if field(&self.original.head, "racer-kind")? != "request"
            || self.deadline > number(&self.original.head, "racer-route-deadline")?
        {
            return Err(Error::Unauthorized);
        }
        Ok(&self.original)
    }
}

/// Admitted ingress with its original proof.
/// Only this module's verifier can construct it. Shared access prevents callers
/// from modifying authenticated fields after verification.
///
/// ```compile_fail
/// use racer::peer::{protocol::AuthenticatedRequest, forwarding::VerifiedRequest};
/// fn bypass_verification(request: AuthenticatedRequest) -> VerifiedRequest {
///     request.into()
/// }
/// ```
///
/// ```compile_fail
/// use racer::peer::forwarding::VerifiedRequest;
/// fn change_verified_route(request: VerifiedRequest) {
///     request.request().route.remaining_attempts = 255;
/// }
/// ```
pub struct VerifiedRequest {
    authenticated: AuthenticatedRequest,
    binding: RequestBinding,
    origin: Peer,
}
impl VerifiedRequest {
    pub fn request(&self) -> &PeerRequest {
        &self.authenticated.request
    }
    pub fn authenticated(&self) -> &AuthenticatedRequest {
        &self.authenticated
    }
    pub fn binding(&self) -> &RequestBinding {
        &self.binding
    }
    pub fn origin(&self) -> &Peer {
        &self.origin
    }
    pub fn into_authenticated(self) -> AuthenticatedRequest {
        self.authenticated
    }
}

/// Verified response bound to one original request, retaining its proof.
/// This is distinct from both an unsigned local result and unverified wire input.
///
/// ```compile_fail
/// use racer::peer::{protocol::AuthenticatedResponse, forwarding::VerifiedResponse};
/// fn bypass_verification(response: AuthenticatedResponse) -> VerifiedResponse {
///     response.into()
/// }
/// ```
///
/// ```compile_fail
/// use racer::peer::{protocol::PeerResponse, forwarding::VerifiedResponse};
/// fn replace_verified_result(mut response: VerifiedResponse) {
///     *response.response() = PeerResponse::Miss;
/// }
/// ```
pub struct VerifiedResponse {
    authenticated: AuthenticatedResponse,
    binding: RequestBinding,
    origin: Peer,
}
impl VerifiedResponse {
    pub fn response(&self) -> &PeerResponse {
        &self.authenticated.response
    }
    pub fn authenticated(&self) -> &AuthenticatedResponse {
        &self.authenticated
    }
    pub fn binding(&self) -> &RequestBinding {
        &self.binding
    }
    pub fn origin(&self) -> &Peer {
        &self.origin
    }
    pub fn into_authenticated(self) -> AuthenticatedResponse {
        self.authenticated
    }
}

impl Forwarding {
    /// Retain the locally emitted request for verification at the transport boundary.
    /// Response verification still checks the original proof and path.
    pub(crate) fn outbound_binding(
        &self,
        request: &AuthenticatedRequest,
    ) -> Result<RequestBinding> {
        let original = &request.authentication.original;
        if node_field(&original.head, "racer-signer")? != *self.signatures.node() {
            return Err(Error::Unauthorized);
        }
        let route = route_state_from_budget(&self.signatures.ctx().clock, &request.request.route)?;
        Ok(RequestBinding {
            original: original.clone(),
            deadline: route.deadline,
            path: [self.signatures.node().clone(), receiver(&original.head)?],
        })
    }
    /// Synchronous authentication and verification facade.
    pub fn new(signatures: Rc<Signatures>) -> Self {
        Self { signatures }
    }
    /// Encode and authenticate a fresh local attempt to the route destination, retaining
    /// request-binding context for its eventual response.
    pub fn authenticate_request(
        &self,
        request: PeerRequest,
    ) -> Result<(AuthenticatedRequest, RequestBinding)> {
        let next = request.route.destination.clone();
        let route = route_state_from_budget(&self.signatures.ctx().clock, &request.route)?;
        if route.deadline <= peer_wire::millis(self.signatures.ctx().clock.wall_now())? {
            return Err(Error::DeadlineExceeded);
        }
        if next == *self.signatures.node() {
            return Err(Error::InvalidRequest);
        }
        let mut head = protocol::request_head(&self.signatures.ctx().clock, &request)?;
        push(&mut head, "racer-receiver", &next.0);
        let original = Arc::new(self.signatures.authenticate(head)?);
        let binding = RequestBinding {
            original: original.clone(),
            deadline: route.deadline,
            path: [self.signatures.node().clone(), next],
        };
        Ok((
            AuthenticatedRequest {
                authentication: ForwardedHead { original },
                request,
            },
            binding,
        ))
    }
    /// Verify the original proof, identity, logical-field agreement, and that
    /// this node is the destination. Socket admission must precede this call.
    pub fn verify_request(&self, request: AuthenticatedRequest) -> Result<VerifiedRequest> {
        let (binding, origin) = self.verify_request_parts(&request)?;
        Ok(VerifiedRequest {
            authenticated: request,
            binding,
            origin,
        })
    }
    fn verify_request_parts(
        &self,
        request: &AuthenticatedRequest,
    ) -> Result<(RequestBinding, Peer)> {
        let original = &request.authentication.original;
        let origin = self.signatures.verify_historical(original)?;
        peer_wire::agrees(
            &original.head,
            &protocol::request_head(&self.signatures.ctx().clock, &request.request)?,
            true,
        )?;
        let route = peer_wire::forwarding::RouteState::from_head(&original.head)?;
        if field(&original.head, "racer-mode")? == "copy" && route.attempts != 0 {
            return Err(Error::Unauthorized);
        }
        if route != route_state_from_budget(&self.signatures.ctx().clock, &request.request.route)?
            || route.destination() != self.signatures.node()
            || receiver(&original.head)? != *self.signatures.node()
            || origin.node() == self.signatures.node()
        {
            return Err(Error::Unauthorized);
        }
        if route.deadline <= peer_wire::millis(self.signatures.ctx().clock.wall_now())? {
            return Err(Error::DeadlineExceeded);
        }
        let binding = RequestBinding {
            original: original.clone(),
            path: [origin.node().clone(), self.signatures.node().clone()],
            deadline: route.deadline,
        };
        Ok((binding, origin))
    }
    /// Authenticate all local outcomes, including misses/errors, against the exact request.
    pub fn authenticate_response(
        &self,
        request: &RequestBinding,
        response: PeerResponse,
    ) -> Result<AuthenticatedResponse> {
        check_request_deadline(request, &self.signatures.ctx().clock)?;
        // A retained request must not outlive its deadline or attribution.
        verify_retained_request(&self.signatures, request)?;
        if request.path[1] != *self.signatures.node() {
            return Err(Error::Unauthorized);
        }
        let mut head =
            protocol::response_head(&response, &proof_digest(&request.original)?, &request.path)?;
        response_matches(&head, &request.original.head)?;
        response_authority(&head, &request.original.head, self.signatures.node())?;
        push(&mut head, "racer-receiver", &request.path[0].0);
        let original = Arc::new(self.signatures.authenticate(head)?);
        Ok(AuthenticatedResponse {
            authentication: ForwardedHead { original },
            response,
        })
    }
    /// Verify the original proof, identity and authenticated logical fields, then check response correlation against the supplied outstanding attempt.
    /// A request ID alone is not sufficient; the request proof digest binds identity,
    /// operation, membership, attempt, and freshness without hashing page bytes.
    ///
    /// ```compile_fail
    /// use racer::{peer::protocol::AuthenticatedResponse, peer::forwarding::Forwarding};
    /// fn unbound_response(auth: &Forwarding, response: AuthenticatedResponse) {
    ///     auth.verify_response(response);
    /// }
    /// ```
    pub fn verify_response(
        &self,
        response: AuthenticatedResponse,
        request: &RequestBinding,
    ) -> Result<VerifiedResponse> {
        let origin = self.verify_response_parts(&response, request)?;
        Ok(Self::finish_response(response, request, origin))
    }
    fn verify_response_parts(
        &self,
        response: &AuthenticatedResponse,
        request: &RequestBinding,
    ) -> Result<Peer> {
        let path = decode_nodes(
            field(
                &response.authentication.original.head,
                "racer-response-path",
            )?
            .as_bytes(),
        )?;
        let expected =
            protocol::response_head(&response.response, &proof_digest(&request.original)?, &path)?;
        self.verify_response_head(&response.authentication, &expected, request)
    }
    fn finish_response(
        mut response: AuthenticatedResponse,
        request: &RequestBinding,
        origin: Peer,
    ) -> VerifiedResponse {
        // Diagnostic context belongs to this received lease, never its shared bytes.
        // Extraction cannot change the verified response's delivery behavior.
        let provenance = (|| {
            let id = |name| -> Result<[u8; 16]> {
                decode_binary(field(&request.original.head, name)?.as_bytes())?
                    .try_into()
                    .map_err(|_| Error::InvalidRequest)
            };
            Ok::<_, Error>(crate::telemetry::PeerProvenance {
                request: crate::model::RequestId(id("racer-request")?),
                attempt: crate::model::AttemptId(id("racer-attempt")?),
                supplier: origin
                    .node()
                    .0
                    .as_bytes()
                    .try_into()
                    .map_err(|_| Error::InvalidRequest)?,
                remote: origin
                    .node()
                    .0
                    .as_bytes()
                    .try_into()
                    .map_err(|_| Error::InvalidRequest)?,
            })
        })()
        .ok();
        if let PeerResponse::Page { ciphertext, .. } = &mut response.response {
            ciphertext.provenance = provenance;
        }
        VerifiedResponse {
            authenticated: response,
            binding: request.clone(),
            origin,
        }
    }

    fn verify_response_head(
        &self,
        auth: &ForwardedHead,
        expected: &MessageHead,
        request: &RequestBinding,
    ) -> Result<Peer> {
        check_request_deadline(request, &self.signatures.ctx().clock)?;
        verify_retained_request(&self.signatures, request)?;
        let origin = self.signatures.verify_historical(&auth.original)?;
        let path = decode_nodes(field(&auth.original.head, "racer-response-path")?.as_bytes())?;
        if path != request.path
            || path[1] != *origin.node()
            || path[0] != *self.signatures.node()
            || receiver(&auth.original.head)? != *self.signatures.node()
        {
            return Err(Error::Unauthorized);
        }
        peer_wire::agrees(&auth.original.head, expected, false)?;
        if decode_binary(field(&auth.original.head, "racer-request-binding")?.as_bytes())?
            != proof_digest(&request.original)?
        {
            return Err(Error::Unauthorized);
        }
        response_matches(&auth.original.head, &request.original.head)?;
        response_authority(&auth.original.head, &request.original.head, origin.node())?;
        Ok(origin)
    }
}
/// Route state derived from the application's authenticated route budget.
fn route_state_from_budget(
    clock: &racer_io::Clock,
    budget: &RouteBudget,
) -> Result<peer_wire::forwarding::RouteState> {
    let mut head = MessageHead {
        start: StartLine::Response { status: 200 },
        headers: Vec::new(),
    };
    protocol::route_headers(clock, &mut head, budget)?;
    peer_wire::forwarding::RouteState::from_head(&head).map_err(Into::into)
}

/// Revalidate retained request authority bounded by its original deadline.
fn verify_retained_request(signatures: &Signatures, binding: &RequestBinding) -> Result<Peer> {
    let authenticated = binding.retained_proof(&signatures.ctx().clock)?;
    signatures
        .verify_retained_request(
            authenticated,
            number(&authenticated.head, "racer-route-deadline")?,
        )
        .map_err(Into::into)
}
use racer_core::route;
fn response_matches(response: &MessageHead, request: &MessageHead) -> Result<()> {
    let outcome = field(response, "racer-outcome")?;
    if outcome == "not-found"
        && !route::not_found_ok(
            &field(request, "racer-operation")?,
            &field(request, "racer-mode")?,
            &field(request, "racer-selector")?,
        )
    {
        return Err(Error::Unauthorized);
    }
    let typed = route::Outcome::from_wire(&outcome);
    if typed.is_prefetch() {
        // Results answer exactly the requested pages, in order, and a probe
        // reports only residency.
        if field(request, "racer-operation")? != "prefetch" {
            return Err(Error::Unauthorized);
        }
        let pages = decode_binary(field(request, "racer-prefetch-pages")?.as_bytes())?;
        let results = decode_binary(field(response, "racer-prefetch-results")?.as_bytes())?;
        let probe = matches!(
            field(request, "racer-prefetch-action")?.as_str(),
            "probe" | "handoff"
        );
        let pages = racer_core::prefetch::decode_pages(&pages).ok_or(Error::Unauthorized)?;
        let results = racer_core::prefetch::decode_results(&results).ok_or(Error::Unauthorized)?;
        if !racer_core::prefetch::results_answer(&results, pages.len(), probe) {
            return Err(Error::Unauthorized);
        }
        return Ok(());
    }
    if !typed.echoes_operation() {
        return Ok(());
    }
    if field(request, "racer-operation")? != outcome {
        return Err(Error::Unauthorized);
    }
    for name in ["racer-cache", "racer-key"] {
        if field(response, name)? != field(request, name)? {
            return Err(Error::Unauthorized);
        }
    }
    if let Some(etag) = request.unique("racer-etag")?
        && response.unique("racer-etag")? != Some(etag)
    {
        return Err(Error::Unauthorized);
    }
    if outcome == "page" && field(response, "racer-page")? != field(request, "racer-page")? {
        return Err(Error::Unauthorized);
    }
    Ok(())
}
/// Only the requested destination may assert successful data or authoritative
/// absence.
fn response_authority(
    response: &MessageHead,
    request: &MessageHead,
    signer: &NodeId,
) -> Result<()> {
    let outcome = route::Outcome::from_wire(&field(response, "racer-outcome")?);
    if outcome.asserts_success() && signer != &node_field(request, "racer-route-destination")? {
        return Err(Error::Unauthorized);
    }
    Ok(())
}
fn check_request_deadline(request: &RequestBinding, clock: &racer_io::Clock) -> Result<()> {
    if request.deadline <= peer_wire::millis(clock.wall_now())? {
        return Err(Error::DeadlineExceeded);
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::admission::AdmissionPolicy;
    use crate::admission::ResourceClass;
    use crate::config::Limits;
    use crate::model::MetadataSelector;
    use crate::model::Nonce;
    use crate::model::*;
    use crate::peer::protocol::FetchMode;
    use crate::peer::protocol::Operation;
    use crate::runtime::RequestScope;
    use crate::security::EncryptedAuthorization;
    use crate::security::OpaqueMetadata;
    use crate::security::PeerOriginContext;
    use crate::test_support::security::clone_head;
    use crate::test_support::security::network;
    use crate::test_support::security::node;
    use racer_wire::control::KeyId;
    use std::time::Duration;
    use std::time::Instant;
    fn wire_ciphertext(envelope: PageEnvelope, length: usize) -> crate::memory::CiphertextPage {
        crate::memory::CiphertextPage {
            pinned: true,
            provenance: None,
            inner: Arc::new(crate::memory::CiphertextBytes {
                pins: Default::default(),
                envelope,
                storage: crate::memory::fixture_ciphertext_storage(
                    &flow_control::Quotas::new(AdmissionPolicy::new(
                        crate::test_support::cluster::config(false).limits,
                    )),
                    None,
                    &vec![0; length],
                ),
            }),
        }
    }
    fn request(env: &racer_io::Env, id: u8) -> PeerRequest {
        let n = std::num::NonZeroUsize::new(1024 * 1024).unwrap();
        let admission = flow_control::Quotas::new(AdmissionPolicy::new(Limits {
            plaintext_bytes: n,
            ciphertext_bytes: n,
            dirty_bytes: n,
            registered_bytes: n,
            request_context_bytes: n,
            flights: n,
            waiters_per_flight: n,
            queue_entries: n,
            connections_per_neighbor: n,
            client_connections: n,
            peer_connections: n,
            outbound_connections: n,
            range_window_pages: n,
            header_bytes: n,
            retained_snapshots: n,
            metadata_entries: n,
        }));
        let object = ObjectId {
            cache: CacheId(node(88).0),
            key: CacheKey([7; 32]),
        };
        let scope = RequestScope::on(
            &env.ctx.clock,
            RequestId([id; 16]),
            Instant::now() + Duration::from_secs(30),
        )
        .unwrap();
        PeerRequest {
            operation: Operation::Metadata {
                object: object.clone(),
                selector: MetadataSelector::Pinned(StrongEtag::parse(b"\"version\"").unwrap()),
                mode: FetchMode::CopyOnly,
            },
            route: RouteBudget {
                membership: MembershipVersion(1),
                request: scope.request,
                attempt: AttemptId([2; 16]),
                destination: node(2),
                remaining_attempts: 0,
                deadline: scope.deadline,
            },
            origin: PeerOriginContext {
                object,
                request: scope.request,
                attempt: AttemptId([2; 16]),
                metadata: Some(OpaqueMetadata::from_header(b"opaque\xff").unwrap()),
                authorization: Some(EncryptedAuthorization {
                    key_id: KeyId([3; 16]),
                    nonce: Nonce([4; 24]),
                    ciphertext: vec![5; 32],
                }),
                reservation: admission
                    .reserve(None, ResourceClass::RequestContext, 1024)
                    .unwrap(),
                scope,
            },
        }
    }
    fn copy_response(response: &AuthenticatedResponse) -> AuthenticatedResponse {
        AuthenticatedResponse {
            authentication: ForwardedHead {
                original: Arc::new(clone_head(&response.authentication.original)),
            },
            response: PeerResponse::Miss,
        }
    }
    #[test]
    fn retained_request_survives_until_deadline_but_not_forgery() {
        let clock = racer_io::SimClock::new_at(931, Instant::now(), std::time::SystemTime::now());
        let environment = clock.ctx(0);
        let env = racer_io::Env::new(racer_io::Driver::Uring, environment.clone());
        let signatures = network(&env, 3);
        let sender = Forwarding::new(signatures[0].clone());
        let receiver = Forwarding::new(signatures[2].clone());
        let mut logical = request(&env, 44);
        logical.route.deadline.0 = env.ctx.now() + Duration::from_secs(120);
        let (authenticated, binding) = sender.authenticate_request(logical).unwrap();
        let admitted = receiver.verify_request(authenticated).unwrap();
        clock.advance(Duration::from_secs(61));
        let response = receiver
            .authenticate_response(admitted.binding(), PeerResponse::Miss)
            .unwrap();
        let mut forged = binding.clone();
        let mut proof = clone_head(&forged.original);
        proof.peer = Some(peer_wire::test_util::peer(&node(1)));
        forged.original = Arc::new(proof);
        assert!(
            sender
                .verify_response(copy_response(&response), &forged)
                .is_err()
        );
        let mut forged_field = binding.clone();
        let mut proof = clone_head(&forged_field.original);
        proof
            .head
            .headers
            .iter_mut()
            .find(|h| h.name == "racer-attempt")
            .unwrap()
            .value[0] ^= 1;
        forged_field.original = Arc::new(proof);
        assert!(
            sender
                .verify_response(copy_response(&response), &forged_field)
                .is_err()
        );
        verify_retained_request(&signatures[2], admitted.binding()).unwrap();
        let mut wrong_path = binding.clone();
        wrong_path.path = [node(1), node(0)];
        assert!(
            sender
                .verify_response(copy_response(&response), &wrong_path)
                .is_err()
        );
        sender
            .verify_response(copy_response(&response), &binding)
            .unwrap();
        clock.advance(Duration::from_secs(59));
        assert!(matches!(
            receiver.authenticate_response(admitted.binding(), PeerResponse::Miss),
            Err(Error::DeadlineExceeded)
        ));
        assert!(matches!(
            sender.verify_response(response, &binding),
            Err(Error::DeadlineExceeded)
        ));
    }

    #[test]
    fn every_authenticated_request_field_must_agree_with_the_logical_request() {
        let env = racer_io::Env::host();
        let signatures = network(&env, 3);
        let receiver = Forwarding::new(signatures[1].clone());
        let fields = protocol::request_head(&env.ctx.clock, &request(&env, 1))
            .unwrap()
            .headers;
        for field in fields {
            let logical = request(&env, 1);
            let mut head = protocol::request_head(&env.ctx.clock, &logical).unwrap();
            head.headers
                .iter_mut()
                .find(|h| h.name == field.name)
                .unwrap()
                .value
                .push(b'x');
            push(&mut head, "racer-receiver", node(1).0);
            // Malformed transport fields can be rejected before signing; every
            // otherwise well-formed, validly authenticated disagreement must fail ingress.
            if let Ok(original) = signatures[0].authenticate(head) {
                assert!(
                    receiver
                        .verify_request(AuthenticatedRequest {
                            authentication: ForwardedHead {
                                original: Arc::new(original)
                            },
                            request: logical,
                        })
                        .is_err(),
                    "accepted authenticated logical disagreement {}",
                    field.name
                );
            }
        }
    }
    #[test]
    fn route_membership_and_identifier_sizes_are_validated_before_admission() {
        let env = racer_io::Env::host();
        let signatures = network(&env, 3);
        let sender = Forwarding::new(signatures[0].clone());
        let receiver = Forwarding::new(signatures[1].clone());
        let mut zero = request(&env, 1);
        zero.route.membership.0 = 0;
        assert!(sender.authenticate_request(zero).is_err());
        for (name, value) in [
            ("racer-route-membership", "0".to_owned()),
            ("racer-route-request", peer_wire::binary(&[1; 15])),
            ("racer-route-attempt", peer_wire::binary(&[2; 17])),
        ] {
            let logical = request(&env, 1);
            let mut head = protocol::request_head(&env.ctx.clock, &logical).unwrap();
            head.headers
                .iter_mut()
                .find(|h| h.name == name)
                .unwrap()
                .value = value.into_bytes();
            push(&mut head, "racer-receiver", node(1).0);
            let original = signatures[0].authenticate(head).unwrap();
            assert!(
                receiver
                    .verify_request(AuthenticatedRequest {
                        authentication: ForwardedHead {
                            original: Arc::new(original)
                        },
                        request: logical,
                    })
                    .is_err(),
                "accepted malformed {name}"
            );
        }
    }
    #[test]
    fn every_negative_outcome_is_authenticated_and_bound_to_the_exact_attempt() {
        let env = racer_io::Env::host();
        let signatures = network(&env, 3);
        let sender = Forwarding::new(signatures[0].clone());
        let receiver = Forwarding::new(signatures[2].clone());
        let (authenticated, binding) = sender.authenticate_request(request(&env, 1)).unwrap();
        // A distinct attempt has a distinct authenticated binding. Session ordering
        // distinguishes repeated transport sends of an identical historical proof.
        let (_, other) = sender.authenticate_request(request(&env, 2)).unwrap();
        let admitted = receiver.verify_request(authenticated).unwrap();
        for outcome in [
            PeerResponse::Miss,
            PeerResponse::VersionUnavailable,
            PeerResponse::Unavailable,
            PeerResponse::Overloaded,
            PeerResponse::OriginRejected,
            PeerResponse::OriginForbidden,
        ] {
            let authenticated = receiver
                .authenticate_response(admitted.binding(), outcome)
                .unwrap();
            // An authentic response cannot substitute for another authenticated attempt.
            let substituted = AuthenticatedResponse {
                authentication: ForwardedHead {
                    original: authenticated.authentication.original.clone(),
                },
                response: match &authenticated.response {
                    PeerResponse::Miss => PeerResponse::Miss,
                    PeerResponse::VersionUnavailable => PeerResponse::VersionUnavailable,
                    PeerResponse::Unavailable => PeerResponse::Unavailable,
                    PeerResponse::Overloaded => PeerResponse::Overloaded,
                    PeerResponse::OriginForbidden => PeerResponse::OriginForbidden,
                    _ => PeerResponse::OriginRejected,
                },
            };
            assert!(sender.verify_response(substituted, &other).is_err());
            sender.verify_response(authenticated, &binding).unwrap();
        }
    }
    #[test]
    fn authenticated_attempt_ceiling_survives_decode_and_rejects_tamper_and_hop_refills() {
        let env = racer_io::Env::host();
        let signatures = network(&env, 4);
        let f: Vec<_> = signatures
            .iter()
            .map(|s| Forwarding::new(s.clone()))
            .collect();
        let acquire = |id| {
            let mut logical = request(&env, id);
            if let Operation::Metadata { mode, .. } = &mut logical.operation {
                *mode = FetchMode::Acquire;
            }
            logical.route.destination = node(1);
            logical.route.remaining_attempts = 7;
            logical
        };
        for value in ["4294967296", "-1", "01", "+1"] {
            let mut head = protocol::request_head(&env.ctx.clock, &acquire(9)).unwrap();
            head.headers
                .iter_mut()
                .find(|h| h.name == "racer-route-attempts")
                .unwrap()
                .value = value.as_bytes().to_vec();
            assert!(peer_wire::forwarding::RouteState::from_head(&head).is_err());
        }
        let mut maximum = acquire(9);
        maximum.route.remaining_attempts = u32::MAX;
        let (maximum, _) = f[0].authenticate_request(maximum).unwrap();
        assert_eq!(
            f[1].verify_request(maximum)
                .unwrap()
                .request()
                .route
                .remaining_attempts,
            u32::MAX
        );
        let (mut tampered, _) = f[0].authenticate_request(acquire(10)).unwrap();
        tampered.request.route.remaining_attempts = 8;
        assert!(f[1].verify_request(tampered).is_err());

        let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
            crate::test_support::cluster::config(false).limits,
        )));
        let codec = crate::peer::protocol::SecurityCodec::new(
            admission.clone(),
            crate::memory::BufferPool::new(admission),
        );
        let logical = acquire(11);
        let scope = logical.origin.scope().clone();
        let (outbound, _) = f[0].authenticate_request(logical).unwrap();
        let decoded = codec.request(outbound.authentication, &scope).unwrap();
        assert_eq!(decoded.request.route.remaining_attempts, 7);
        assert_eq!(
            f[1].verify_request(decoded)
                .unwrap()
                .request()
                .route
                .remaining_attempts,
            7
        );

        let mut copy = request(&env, 12);
        copy.route.remaining_attempts = 1;
        assert!(f[0].authenticate_request(copy).is_err());
        // A correctly authenticated CopyOnly original cannot carry credits.
        let mut copy = request(&env, 12);
        let mut original_head = protocol::request_head(&env.ctx.clock, &copy).unwrap();
        original_head
            .headers
            .iter_mut()
            .find(|h| h.name == "racer-route-attempts")
            .unwrap()
            .value = b"7".to_vec();
        push(&mut original_head, "racer-receiver", &node(1).0);
        let original = Arc::new(signatures[0].authenticate(original_head).unwrap());
        copy.route.remaining_attempts = 7;
        assert!(
            f[1].verify_request(AuthenticatedRequest {
                authentication: ForwardedHead { original },
                request: copy
            })
            .is_err()
        );
    }

    #[test]
    fn origin_forbidden_is_authenticated_403_and_cannot_substitute_rejected_401() {
        let env = racer_io::Env::host();
        let signatures = network(&env, 3);
        let sender = Forwarding::new(signatures[0].clone());
        let receiver = Forwarding::new(signatures[2].clone());
        let (authenticated, binding) = sender.authenticate_request(request(&env, 14)).unwrap();
        let admitted = receiver.verify_request(authenticated).unwrap();
        for (outcome, status, substitute) in [
            (
                PeerResponse::OriginForbidden,
                403,
                PeerResponse::OriginRejected,
            ),
            (
                PeerResponse::OriginRejected,
                401,
                PeerResponse::OriginForbidden,
            ),
        ] {
            let reply = receiver
                .authenticate_response(admitted.binding(), outcome)
                .unwrap();
            assert!(
                matches!(reply.authentication.original.head.start,StartLine::Response{status:s} if s==status)
            );
            let bad = AuthenticatedResponse {
                authentication: ForwardedHead {
                    original: reply.authentication.original.clone(),
                },
                response: substitute,
            };
            assert!(sender.verify_response(bad, &binding).is_err());
            let mut bad_head = clone_head(&reply.authentication.original);
            bad_head.head.start = StartLine::Response { status: 200 };
            let bad = AuthenticatedResponse {
                authentication: ForwardedHead {
                    original: Arc::new(bad_head),
                },
                response: if status == 403 {
                    PeerResponse::OriginForbidden
                } else {
                    PeerResponse::OriginRejected
                },
            };
            assert!(sender.verify_response(bad, &binding).is_err());
            sender.verify_response(reply, &binding).unwrap();
        }
    }
    fn prefetch_request(
        env: &racer_io::Env,
        id: u8,
        action: crate::peer::protocol::PrefetchAction,
    ) -> PeerRequest {
        let mut request = request(env, id);
        request.operation = Operation::Prefetch {
            version: ObjectVersion {
                object: request.origin.object.clone(),
                etag: StrongEtag::parse(b"\"version\"").unwrap(),
            },
            action,
        };
        request.route.remaining_attempts = 4;
        request.route.destination = node(1);
        request
    }
    fn prefetch_fill(pages: Vec<u64>) -> crate::peer::protocol::PrefetchAction {
        crate::peer::protocol::PrefetchAction::Fill {
            pin: None,
            page_size: crate::model::PageSize::DEFAULT,
            pages,
            length: 8 * PAGE_BYTES + 1,
            content_type: Some(
                crate::model::ContentType::parse(b"application/octet-stream").unwrap(),
            ),
            priority: racer_core::prefetch::Priority::High,
        }
    }
    /// The largest request proof (8 KiB metadata, 8 KiB plus tag of sealed
    /// authorization, and a 256-page prefetch list) fits `MAX_PROOF_HEAD`, and
    /// nine such proofs with the most chains one message can attach and the outer
    /// session fields fit `MAX_ENVELOPE_HEAD`.
    #[test]
    fn maximum_request_proof_and_envelope_fit_their_limits() {
        use crate::peer::protocol::{MAX_ENVELOPE_HEAD, MAX_PROOF_HEAD};
        use peer_wire::encode_envelope;
        let env = racer_io::Env::host();
        let signatures = network(&env, 2);
        let forwarding = Forwarding::new(signatures[0].clone());
        let mut request = prefetch_request(
            &env,
            31,
            crate::peer::protocol::PrefetchAction::Fill {
                pin: Some(crate::peer::protocol::PrefillPin {
                    uid: "11111111-1111-4111-8111-111111111111".into(),
                    sequence: u64::MAX,
                    resident_only: true,
                }),
                page_size: crate::model::PageSize::DEFAULT,
                pages: (0..racer_core::prefetch::MAX_OPERATION_PAGES as u64).collect(),
                length: racer_core::prefetch::MAX_OPERATION_PAGES as u64 * PAGE_BYTES,
                content_type: Some(
                    crate::model::ContentType::parse(b"application/octet-stream").unwrap(),
                ),
                priority: racer_core::prefetch::Priority::High,
            },
        );
        request.origin.metadata = Some(OpaqueMetadata::from_header(&[b'm'; 8192]).unwrap());
        request.origin.authorization = Some(EncryptedAuthorization {
            key_id: KeyId([3; 16]),
            nonce: Nonce([4; 24]),
            ciphertext: vec![0xff; 8192 + 16],
        });
        let (authenticated, _) = forwarding.authenticate_request(request).unwrap();
        let codec = crate::http::Codec::new(MAX_ENVELOPE_HEAD);
        let proof = codec
            .encode_head(&authenticated.authentication.original.head)
            .unwrap()
            .len();
        assert!(
            proof > 22 * 1024,
            "fixture reaches the documented size: {proof}"
        );
        assert!(proof <= MAX_PROOF_HEAD, "{proof} > {MAX_PROOF_HEAD}");

        let original = &authenticated.authentication.original;
        let auth = ForwardedHead {
            original: original.clone(),
        };
        let mut head = encode_envelope(&auth, false, 0).unwrap();
        push(&mut head, "racer-sequence", u64::MAX);
        push(&mut head, "racer-mac", peer_wire::binary(&[0; 32]));
        let outer = head;
        let envelope = codec.encode_head(&outer).unwrap().len();
        assert!(
            envelope <= MAX_ENVELOPE_HEAD,
            "{envelope} > {MAX_ENVELOPE_HEAD}"
        );
    }
    #[test]
    fn prefetch_actions_round_trip_and_bind_their_results() {
        use crate::peer::protocol::PrefetchAction;
        use crate::peer::protocol::SecurityCodec;
        use peer_wire::decode_envelope;
        use peer_wire::encode_envelope;
        use racer_core::prefetch::{FailCode, PageResult};
        let env = racer_io::Env::host();
        let signatures = network(&env, 2);
        let f: Vec<_> = signatures
            .iter()
            .map(|s| Forwarding::new(s.clone()))
            .collect();
        let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
            crate::test_support::cluster::config(false).limits,
        )));
        let codec =
            SecurityCodec::new(admission.clone(), crate::memory::BufferPool::new(admission));
        let fill_results = vec![
            PageResult::Admitted,
            PageResult::Resident,
            PageResult::Deferred {
                retry_after_ms: 300,
            },
            PageResult::Failed(FailCode::Unavailable),
        ];
        let probe_results = vec![
            PageResult::Resident,
            PageResult::Failed(FailCode::NotResident),
        ];
        let mut pinned = prefetch_fill(vec![3]);
        if let PrefetchAction::Fill { pin, .. } = &mut pinned {
            *pin = Some(crate::peer::protocol::PrefillPin {
                uid: "00000000-1111-4000-8000-000000000000".into(),
                sequence: 42,
                resident_only: false,
            });
        }
        let mut handoff = pinned.clone();
        if let PrefetchAction::Fill { pin: Some(pin), .. } = &mut handoff {
            pin.resident_only = true;
        }
        for (id, action, good, wrong) in [
            (
                26,
                handoff,
                PeerResponse::Prefetch(vec![PageResult::Failed(FailCode::NotResident)]),
                PeerResponse::Prefetch(vec![PageResult::Admitted]),
            ),
            (
                24,
                pinned,
                PeerResponse::Prefetch(vec![PageResult::Resident]),
                PeerResponse::Prefetch(vec![PageResult::Failed(FailCode::NotResident)]),
            ),
            (
                21,
                prefetch_fill(vec![0, 2, 5, 8]),
                PeerResponse::Prefetch(fill_results.clone()),
                // Too few results.
                PeerResponse::Prefetch(fill_results[..3].to_vec()),
            ),
            (
                22,
                PrefetchAction::Probe { pages: vec![1, 9] },
                PeerResponse::Prefetch(probe_results.clone()),
                // A probe never reports admitted.
                PeerResponse::Prefetch(vec![PageResult::Admitted, PageResult::Resident]),
            ),
            (
                23,
                prefetch_fill(vec![3]),
                PeerResponse::Prefetch(vec![PageResult::Admitted]),
                // A fill never reports code 0.
                PeerResponse::Prefetch(vec![PageResult::Failed(FailCode::NotResident)]),
            ),
        ] {
            let (authenticated, binding) = f[0]
                .authenticate_request(prefetch_request(&env, id, action.clone()))
                .unwrap();
            let scope = authenticated.request.origin.scope().clone();
            let (auth, _) = decode_envelope(
                encode_envelope(&authenticated.authentication, false, 0).unwrap(),
                false,
                &peer_wire::test_util::AnyPeer,
            )
            .unwrap();
            let decoded = codec.request(auth, &scope).unwrap();
            let Operation::Prefetch {
                version,
                action: decoded_action,
            } = &decoded.request.operation
            else {
                panic!("prefetch operation expected");
            };
            assert_eq!(version.etag, StrongEtag::parse(b"\"version\"").unwrap());
            assert_eq!(decoded_action, &action);
            let admitted = f[1].verify_request(authenticated).unwrap();
            let expected = match &good {
                PeerResponse::Prefetch(results) => results.clone(),
                _ => unreachable!(),
            };
            let response = f[1]
                .authenticate_response(admitted.binding(), good)
                .unwrap();
            let verified = f[0].verify_response(response, &binding).unwrap();
            match verified.response() {
                PeerResponse::Prefetch(results) => assert_eq!(results, &expected),
                _ => panic!("results changed"),
            }
            assert!(
                f[1].authenticate_response(admitted.binding(), wrong)
                    .ok()
                    .is_none_or(|response| f[0].verify_response(response, &binding).is_err()),
                "results that do not answer the request accepted"
            );
            // Whole-operation refusals stay request-bound.
            let response = f[1]
                .authenticate_response(admitted.binding(), PeerResponse::Overloaded)
                .unwrap();
            f[0].verify_response(response, &binding).unwrap();
        }
        // Prefetch results are not valid answers to a data request.
        let mut data = request(&env, 25);
        data.route.destination = node(1);
        let (authenticated, binding) = f[0].authenticate_request(data).unwrap();
        let admitted = f[1].verify_request(authenticated).unwrap();
        assert!(
            f[1].authenticate_response(
                admitted.binding(),
                PeerResponse::Prefetch(vec![PageResult::Resident])
            )
            .ok()
            .is_none_or(|response| f[0].verify_response(response, &binding).is_err())
        );
    }
    #[test]
    fn malformed_prefetch_requests_are_rejected_at_encode_and_decode() {
        use crate::peer::protocol::PrefetchAction;
        use crate::peer::protocol::SecurityCodec;
        use crate::peer::protocol::request_head;
        let env = racer_io::Env::host();
        let fill = |pages: Vec<u64>, length| PrefetchAction::Fill {
            pin: None,
            page_size: crate::model::PageSize::DEFAULT,
            pages,
            length,
            content_type: None,
            priority: racer_core::prefetch::Priority::Normal,
        };
        for action in [
            fill(vec![], PAGE_BYTES),
            fill(vec![1, 0], 2 * PAGE_BYTES),
            fill(vec![1, 1], 2 * PAGE_BYTES),
            fill(vec![2], 2 * PAGE_BYTES),
            fill(vec![0], 0),
            fill((0..257).collect(), 257 * PAGE_BYTES),
            PrefetchAction::Probe { pages: vec![] },
            PrefetchAction::Probe { pages: vec![4, 4] },
        ] {
            assert!(
                request_head(&env.ctx.clock, &prefetch_request(&env, 31, action.clone())).is_err(),
                "{action:?}"
            );
        }
        assert!(
            request_head(
                &env.ctx.clock,
                &prefetch_request(&env, 31, fill((0..256).collect(), 256 * PAGE_BYTES))
            )
            .is_ok()
        );
        let signatures = network(&env, 2);
        let sender = Forwarding::new(signatures[0].clone());
        let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
            crate::test_support::cluster::config(false).limits,
        )));
        let codec =
            SecurityCodec::new(admission.clone(), crate::memory::BufferPool::new(admission));
        let (authenticated, _) = sender
            .authenticate_request(prefetch_request(&env, 32, prefetch_fill(vec![1, 4])))
            .unwrap();
        let scope = authenticated.request.origin.scope().clone();
        let decode = |change: &dyn Fn(&mut Vec<http1::Header>)| {
            let mut head = clone_head(&authenticated.authentication.original);
            change(&mut head.head.headers);
            codec.request(
                ForwardedHead {
                    original: Arc::new(head),
                },
                &scope,
            )
        };
        assert!(decode(&|_| {}).is_ok());
        let set = |name: &'static str, value: Vec<u8>| {
            move |headers: &mut Vec<http1::Header>| {
                headers.iter_mut().find(|h| h.name == name).unwrap().value = value.clone();
            }
        };
        let pages = |list: &[u64]| {
            peer_wire::binary(
                &list
                    .iter()
                    .flat_map(|p| p.to_be_bytes())
                    .collect::<Vec<_>>(),
            )
            .into_bytes()
        };
        for (name, value) in [
            ("racer-prefetch-pages", pages(&[])),
            ("racer-prefetch-pages", pages(&[4, 1])),
            ("racer-prefetch-pages", pages(&[1, 9])),
            ("racer-prefetch-pages", b"AAAA".to_vec()),
            ("racer-prefetch-action", b"hold".to_vec()),
            ("racer-object-length", b"0".to_vec()),
            ("racer-object-length", b"-1".to_vec()),
            ("racer-priority", b"urgent".to_vec()),
            ("racer-content-type", b"not a type".to_vec()),
            ("racer-mode", b"copy".to_vec()),
            ("racer-page-size", b"12345".to_vec()),
            ("racer-page-size", b"33554432".to_vec()),
        ] {
            assert!(
                decode(&set(name, value.clone())).is_err(),
                "accepted {name}={value:?}"
            );
        }
        for name in [
            "racer-prefetch-pages",
            "racer-prefetch-action",
            "racer-object-length",
            "racer-priority",
            "racer-page-size",
        ] {
            assert!(
                decode(&|headers: &mut Vec<http1::Header>| headers.retain(|h| h.name != name))
                    .is_err(),
                "accepted missing {name}"
            );
        }
    }
    /// A fill names the page size its pages were cut at, and the range
    /// check runs at that size: a page past the end at 64 KiB is refused even
    /// though it would be page zero's neighbor at 16 MiB.
    #[test]
    fn prefetch_fill_carries_and_checks_its_page_size() {
        use crate::peer::protocol::{PrefetchAction, SecurityCodec, request_head};
        let small = crate::model::PageSize::new(64 << 10).unwrap();
        let fill = |pages: Vec<u64>| PrefetchAction::Fill {
            pin: None,
            page_size: small,
            pages,
            length: 2 * small.get() + 1,
            content_type: None,
            priority: racer_core::prefetch::Priority::Normal,
        };
        let env = racer_io::Env::host();
        let clock = env.ctx.clock.clone();
        assert!(request_head(&clock, &prefetch_request(&env, 31, fill(vec![3]))).is_err());
        let head = request_head(&clock, &prefetch_request(&env, 31, fill(vec![0, 2]))).unwrap();
        assert_eq!(
            head.unique("racer-page-size").unwrap(),
            Some(b"65536".as_slice())
        );
        let signatures = network(&env, 2);
        let sender = Forwarding::new(signatures[0].clone());
        let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
            crate::test_support::cluster::config(false).limits,
        )));
        let codec =
            SecurityCodec::new(admission.clone(), crate::memory::BufferPool::new(admission));
        let (authenticated, _) = sender
            .authenticate_request(prefetch_request(&env, 32, fill(vec![0, 2])))
            .unwrap();
        let scope = authenticated.request.origin.scope().clone();
        let decoded = codec
            .request(
                ForwardedHead {
                    original: Arc::new(clone_head(&authenticated.authentication.original)),
                },
                &scope,
            )
            .unwrap();
        assert!(matches!(
            decoded.request.operation,
            Operation::Prefetch {
                action: PrefetchAction::Fill { page_size, .. },
                ..
            } if page_size == small
        ));
    }
    #[test]
    fn authenticated_round_trip_response_substitution_and_replay() {
        let env = racer_io::Env::host();
        let signatures = network(&env, 3);
        let f: Vec<_> = signatures
            .iter()
            .map(|s| Forwarding::new(s.clone()))
            .collect();
        let (outbound, binding) = f[0].authenticate_request(request(&env, 1)).unwrap();
        // Only the authenticated destination admits the request.
        assert!(
            f[1].verify_request(AuthenticatedRequest {
                authentication: ForwardedHead {
                    original: Arc::new(clone_head(&outbound.authentication.original)),
                },
                request: request(&env, 1),
            })
            .is_err()
        );
        let destination = f[2].verify_request(outbound).unwrap();
        assert_eq!(destination.origin().node(), &node(0));
        let response = f[2]
            .authenticate_response(destination.binding(), PeerResponse::Miss)
            .unwrap();
        let mut substituted = copy_response(&response);
        substituted.response = PeerResponse::Overloaded;
        assert!(f[0].verify_response(substituted, &binding).is_err());
        let (_, other) = f[0].authenticate_request(request(&env, 9)).unwrap();
        assert!(
            f[0].verify_response(copy_response(&response), &other)
                .is_err()
        );
        // A response is bound to its requester: another node cannot use it.
        assert!(
            f[1].verify_response(copy_response(&response), &binding)
                .is_err()
        );
        for h in &response.authentication.original.head.headers {
            let mut tampered = copy_response(&response);
            let mut head = clone_head(&tampered.authentication.original);
            head.head
                .headers
                .iter_mut()
                .find(|v| v.name == h.name)
                .unwrap()
                .value
                .push(b'x');
            tampered.authentication.original = Arc::new(head);
            assert!(
                f[0].verify_response(tampered, &binding).is_err(),
                "accepted response mutation {}",
                h.name
            );
        }
        // Historical response proofs may be carried by fresh session heads.
        let replay = copy_response(&response);
        f[0].verify_response(response, &binding).unwrap();
        f[0].verify_response(replay, &binding).unwrap();
    }
    #[test]
    fn page_descriptor_fields_and_successful_response_are_bound_exactly() {
        let env = racer_io::Env::host();
        let signatures = network(&env, 3);
        let a = Forwarding::new(signatures[0].clone());
        let b = Forwarding::new(signatures[2].clone());
        let mut request = request(&env, 3);
        let page = PageId {
            version: ObjectVersion {
                object: request.origin.object.clone(),
                etag: StrongEtag::parse(b"\"version\"").unwrap(),
            },
            number: PageNumber(0),
        };
        request.operation = Operation::Page {
            page: page.clone(),
            mode: FetchMode::Acquire,
        };
        let (authenticated, binding) = a.authenticate_request(request).unwrap();
        let admitted = b.verify_request(authenticated).unwrap();
        let metadata = ObjectMetadata {
            content_type: None,
            version: page.version.clone(),
            length: 7,
            expires_at: ExpiresAt::test_time(std::time::SystemTime::now()),
        };
        let ciphertext = wire_ciphertext(
            PageEnvelope {
                page_size: racer_wire::object::PageSize::DEFAULT,
                cipher: crate::model::PageCipher::Xaes256Gcm,
                page,
                key_id: KeyId([6; 16]),
                nonce: Nonce([7; 24]),
                plaintext_length: 7,
                ciphertext_length: 23,
            },
            23,
        );
        let response = b
            .authenticate_response(
                admitted.binding(),
                PeerResponse::Page {
                    metadata: metadata.clone(),
                    ciphertext: ciphertext.clone(),
                },
            )
            .unwrap();
        assert_eq!(
            field(&response.authentication.original.head, "content-range").unwrap(),
            "bytes 0-6/7"
        );
        for change in 0..7 {
            let mut m = metadata.clone();
            let mut envelope = ciphertext.envelope().clone();
            match change {
                0 => envelope.key_id.0[0] ^= 1,
                1 => envelope.nonce.0[0] ^= 1,
                2 => envelope.plaintext_length += 1,
                3 => envelope.ciphertext_length += 1,
                4 => m.length += 1,
                5 => envelope.page.number.0 += 1,
                _ => {
                    m.expires_at =
                        ExpiresAt::from_unix_millis(m.expires_at.to_unix_millis().unwrap() + 1)
                            .unwrap()
                }
            }
            let body = wire_ciphertext(envelope, 23);
            let tampered = AuthenticatedResponse {
                authentication: ForwardedHead {
                    original: response.authentication.original.clone(),
                },
                response: PeerResponse::Page {
                    metadata: m,
                    ciphertext: body,
                },
            };
            assert!(
                a.verify_response(tampered, &binding).is_err(),
                "accepted page field {change}"
            );
        }
        let verified = a.verify_response(response, &binding).unwrap();
        let PeerResponse::Page {
            ciphertext: direct, ..
        } = verified.response()
        else {
            panic!("page");
        };
        let provenance = direct.provenance.unwrap();
        assert_eq!(&provenance.supplier, node(2).0.as_bytes());
        assert_eq!(provenance.remote, provenance.supplier);
        assert_eq!(provenance.request, admitted.request().origin.request);
        assert_eq!(provenance.attempt, admitted.request().origin.attempt);
        assert!(
            ciphertext.provenance.is_none(),
            "shared bytes must not share acquisition identity"
        );
    }
    #[test]
    fn validly_authenticated_page_must_match_the_requested_version_and_page() {
        let env = racer_io::Env::host();
        let signatures = network(&env, 3);
        let sender = Forwarding::new(signatures[0].clone());
        let mut local = request(&env, 1);
        let requested = PageId {
            version: ObjectVersion {
                object: local.origin.object.clone(),
                etag: StrongEtag::parse(b"\"version\"").unwrap(),
            },
            number: PageNumber(0),
        };
        local.operation = Operation::Page {
            page: requested.clone(),
            mode: FetchMode::CopyOnly,
        };
        let (_, binding) = sender.authenticate_request(local).unwrap();
        for change in 0..2 {
            let mut page = requested.clone();
            if change == 0 {
                page.version.etag = StrongEtag::parse(b"\"another-version\"").unwrap();
            } else {
                page.number = PageNumber(1);
            }
            let metadata = ObjectMetadata {
                content_type: None,
                version: page.version.clone(),
                length: page.number.0 * PAGE_BYTES + 3,
                expires_at: ExpiresAt::test_time(std::time::SystemTime::now()),
            };
            let ciphertext = wire_ciphertext(
                PageEnvelope {
                    page_size: racer_wire::object::PageSize::DEFAULT,
                    cipher: crate::model::PageCipher::Xaes256Gcm,
                    page,
                    key_id: KeyId([3; 16]),
                    nonce: Nonce([4; 24]),
                    plaintext_length: 3,
                    ciphertext_length: 19,
                },
                19,
            );
            let response = PeerResponse::Page {
                metadata,
                ciphertext,
            };
            let mut head = protocol::response_head(
                &response,
                &proof_digest(&binding.original).unwrap(),
                &[node(0), node(2)],
            )
            .unwrap();
            push(&mut head, "racer-receiver", node(0).0);
            let authenticated = AuthenticatedResponse {
                authentication: ForwardedHead {
                    original: Arc::new(signatures[2].authenticate(head).unwrap()),
                },
                response,
            };
            assert!(sender.verify_response(authenticated, &binding).is_err());
        }
    }
    #[test]
    fn exact_request_agreement_credentials_mode_identity_and_route() {
        let env = racer_io::Env::host();
        let signatures = network(&env, 3);
        let f: Vec<_> = signatures
            .iter()
            .map(|s| Forwarding::new(s.clone()))
            .collect();
        for change in 0..10 {
            let (mut authenticated, _) = f[0].authenticate_request(request(&env, 1)).unwrap();
            match change {
                0 => {
                    if let Operation::Metadata { mode, .. } = &mut authenticated.request.operation {
                        *mode = FetchMode::Acquire;
                    }
                }
                1 => authenticated.request.origin.metadata = None,
                2 => {
                    authenticated
                        .request
                        .origin
                        .authorization
                        .as_mut()
                        .unwrap()
                        .ciphertext[0] ^= 1
                }
                3 => {
                    authenticated
                        .request
                        .origin
                        .authorization
                        .as_mut()
                        .unwrap()
                        .nonce
                        .0[0] ^= 1
                }
                4 => {
                    authenticated
                        .request
                        .origin
                        .authorization
                        .as_mut()
                        .unwrap()
                        .key_id
                        .0[0] ^= 1
                }
                5 => authenticated.request.route.membership.0 += 1,
                6 => authenticated.request.route.remaining_attempts += 1,
                7 => authenticated.request.route.deadline.0 += Duration::from_secs(1),
                8 => {
                    if let Operation::Metadata { selector, .. } =
                        &mut authenticated.request.operation
                    {
                        *selector = MetadataSelector::Fresh;
                    }
                }
                _ => authenticated.request.origin.object.key.0[0] ^= 1,
            }
            assert!(
                f[1].verify_request(authenticated).is_err(),
                "accepted logical mutation {change}"
            );
        }
    }
    #[test]
    fn successful_metadata_must_match_original_object_pin_and_operation() {
        use crate::model::ExpiresAt;
        use crate::model::ObjectMetadata;
        let env = racer_io::Env::host();
        let signatures = network(&env, 3);
        let f: Vec<_> = signatures
            .iter()
            .map(|s| Forwarding::new(s.clone()))
            .collect();
        let (authenticated, _) = f[0].authenticate_request(request(&env, 1)).unwrap();
        let admitted = f[2].verify_request(authenticated).unwrap();
        let good = ObjectMetadata {
            content_type: Some(crate::model::ContentType::parse(b"text/plain").unwrap()),
            version: ObjectVersion {
                object: admitted.request().origin.object.clone(),
                etag: StrongEtag::parse(b"\"version\"").unwrap(),
            },
            length: 20,
            expires_at: ExpiresAt::test_time(std::time::SystemTime::now()),
        };
        f[2].authenticate_response(admitted.binding(), PeerResponse::Metadata(good.clone()))
            .unwrap();
        let (authenticated, binding) = f[0].authenticate_request(request(&env, 2)).unwrap();
        let admitted_typed = f[2].verify_request(authenticated).unwrap();
        let mut authenticated = f[2]
            .authenticate_response(
                admitted_typed.binding(),
                PeerResponse::Metadata(good.clone()),
            )
            .unwrap();
        assert_eq!(
            field(
                &authenticated.authentication.original.head,
                "racer-metadata-version"
            )
            .unwrap(),
            "1"
        );
        assert_eq!(
            field(
                &authenticated.authentication.original.head,
                "content-length"
            )
            .unwrap(),
            "0"
        );
        if let PeerResponse::Metadata(metadata) = &mut authenticated.response {
            metadata.content_type = Some(crate::model::ContentType::parse(b"text/html").unwrap());
        }
        assert!(
            f[0].verify_response(authenticated, &binding).is_err(),
            "MIME metadata is covered by authenticated agreement"
        );
        let mut bad = good.clone();
        bad.version.etag = StrongEtag::parse(b"\"other\"").unwrap();
        assert!(
            f[2].authenticate_response(admitted.binding(), PeerResponse::Metadata(bad))
                .is_err()
        );
        let mut bad = good;
        bad.version.object.key.0[0] ^= 1;
        assert!(
            f[2].authenticate_response(admitted.binding(), PeerResponse::Metadata(bad))
                .is_err()
        );
    }
    #[test]
    fn deadline_roundtrip_and_verified_mailbox_ownership() {
        let env = racer_io::Env::host();
        let deadline = racer_io::deadline::Deadline(Instant::now() + Duration::from_secs(20));
        let value = protocol::encode_deadline(&env.ctx.clock, deadline).unwrap();
        let decoded = racer_io::deadline::Deadline(
            peer_wire::decode_deadline(&env.ctx.clock, value).unwrap(),
        );
        assert_eq!(
            protocol::encode_deadline(&env.ctx.clock, decoded).unwrap(),
            value
        );
        assert!(decoded.0 <= deadline.0);
        fn send<T: Send>() {}
        send::<VerifiedRequest>();
        send::<VerifiedResponse>();
        send::<RequestBinding>();
    }
}
