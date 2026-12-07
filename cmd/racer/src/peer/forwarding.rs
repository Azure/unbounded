//! Sign and verify the heads of one direct exchange and bind each response to
//! the exact request it answers.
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
//!     let (outbound, outstanding) = requester.sign_request(request)?;
//!     let admitted = destination.verify_request(outbound)?;
//!     let reply_binding = admitted.binding().clone();
//!     let unsigned = local.serve_peer(admitted, membership, scope).await?;
//!     let response = destination.sign_response(&reply_binding, unsigned)?;
//!     requester.verify_response(response, &outstanding)
//! }
//! ```
use crate::error::Error;
use crate::error::Result;
use crate::peer::protocol;
use crate::peer::protocol::PeerRequest;
use crate::peer::protocol::PeerResponse;
use crate::peer::protocol::Signatures;
use crate::peer::protocol::SignedHead;
use crate::peer::protocol::SignedRequest;
use crate::peer::protocol::SignedResponse;
use crate::peer::protocol::field;
use crate::peer::protocol::node_field;
use crate::peer::protocol::number;
use crate::peer::protocol::push;
use crate::peer::protocol::receiver;
use crate::peer::protocol::signed_digest;
use crate::topology::RouteBudget;
use http1::MessageHead;
use http1::StartLine;
use racer_crypto::identity::VerifiedPeer;
#[cfg(test)]
use racer_wire::control::CacheId;
#[cfg(test)]
use racer_wire::control::MembershipVersion;
use racer_wire::control::NodeId;
use std::rc::Rc;
use std::sync::Arc;

pub struct Forwarding {
    signatures: Rc<Signatures>,
    crypto: Option<Rc<crate::security::CryptoClient>>,
}

enum EnvelopeInput {
    Request(SignedRequest),
    Response(SignedResponse, RequestBinding),
}

/// Verified owners returned through the bounded crypto completion queue.
pub enum EnvelopeOutput {
    Request(VerifiedRequest),
    Response(VerifiedResponse),
}

/// Owned envelopes and shared epochs, with no worker-local Rc graph.
pub struct EnvelopeJob {
    keys: racer_crypto::identity::Keyring,
    certificates: racer_crypto::identity::CertificateVerifier,
    ctx: racer_io::WorkerCtx,
    input: EnvelopeInput,
}

impl EnvelopeJob {
    pub(crate) fn verify(
        self,
        scope: &crate::runtime::RequestScope,
    ) -> crate::security::CryptoOutcome {
        let Self {
            keys,
            certificates,
            ctx,
            input,
        } = self;
        let certificates = Rc::new(certificates.into_local());
        let verifier = Forwarding::new(Rc::new(Signatures::new(Rc::new(keys), certificates, ctx)));
        let proof = scope
            .check()
            .and_then(|()| match &input {
                EnvelopeInput::Request(request) => verifier.verify_request_parts(request),
                EnvelopeInput::Response(response, binding) => verifier
                    .verify_response_parts(response, binding)
                    .map(|origin| (binding.clone(), origin)),
            })
            .and_then(|proof| {
                scope.check()?;
                Ok(proof)
            });
        match proof {
            Ok((binding, origin)) => {
                let output = match input {
                    EnvelopeInput::Request(signed) => EnvelopeOutput::Request(VerifiedRequest {
                        signed,
                        binding,
                        origin,
                    }),
                    EnvelopeInput::Response(response, _) => EnvelopeOutput::Response(
                        Forwarding::finish_response(response, &binding, origin),
                    ),
                };
                crate::security::CryptoOutcome::Completed(
                    crate::security::CryptoOutput::EnvelopeVerified(Box::new(output)),
                )
            }
            Err(error) => {
                let (keys, certificates) = verifier.signatures.for_offload();
                crate::security::CryptoOutcome::Failed {
                    input: crate::security::CryptoInput::VerifyEnvelope(Box::new(Self {
                        keys,
                        certificates,
                        ctx: verifier.signatures.ctx().clone(),
                        input,
                    })),
                    error,
                }
            }
        }
    }
}
pub use peer_wire::ForwardedHead;

/// Opaque outstanding-request context, minted only by request signing or ingress
/// verification. Retains the exact original head/signature, not just a request ID.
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
    original: Arc<SignedHead>,
    /// The requester, then the responder.
    path: [NodeId; 2],
    deadline: u64,
}
impl RequestBinding {
    pub(crate) fn retained_proof(&self, clock: &racer_io::Clock) -> Result<&SignedHead> {
        check_request_deadline(self, clock)?;
        if field(&self.original.head, "racer-kind")? != "request"
            || self.deadline > number(&self.original.head, "racer-route-deadline")?
        {
            return Err(Error::Unauthorized);
        }
        Ok(&self.original)
    }
}

/// Admitted ingress with its original signature.
/// Only this module's verifier can construct it. Shared access prevents callers
/// from modifying signed fields after verification.
///
/// ```compile_fail
/// use racer::peer::{protocol::SignedRequest, forwarding::VerifiedRequest};
/// fn bypass_verification(request: SignedRequest) -> VerifiedRequest {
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
    signed: SignedRequest,
    binding: RequestBinding,
    origin: VerifiedPeer,
}
impl VerifiedRequest {
    /// A provider may project its authenticated compact demand onto one selected
    /// page for the existing Fill implementation. This value must never be relayed
    /// or reverified: its immutable binding still names the full subscription.
    pub(crate) fn select_page(mut self, page: crate::model::PageId) -> Result<Self> {
        use crate::peer::protocol::FetchMode;
        use crate::peer::protocol::Operation;
        let Operation::Subscribe { subscription, mode } = &self.signed.request.operation else {
            return Err(Error::InvalidRequest);
        };
        if page.version != subscription.version || !subscription.demand.contains(page.number.0) {
            return Err(Error::Unauthorized);
        }
        let mode = match mode {
            FetchMode::Acquire => FetchMode::Acquire,
            FetchMode::CopyOnly => FetchMode::CopyOnly,
            FetchMode::Offer | FetchMode::Ping => return Err(Error::InvalidRequest),
        };
        self.signed.request.operation = Operation::Page { page, mode };
        Ok(self)
    }
    pub fn request(&self) -> &PeerRequest {
        &self.signed.request
    }
    pub fn signed(&self) -> &SignedRequest {
        &self.signed
    }
    pub fn binding(&self) -> &RequestBinding {
        &self.binding
    }
    pub fn origin(&self) -> &VerifiedPeer {
        &self.origin
    }
    pub fn into_signed(self) -> SignedRequest {
        self.signed
    }
}

/// Verified response bound to one original request, retaining every signature.
/// This is distinct from both an unsigned local result and unverified wire input.
///
/// ```compile_fail
/// use racer::peer::{protocol::SignedResponse, forwarding::VerifiedResponse};
/// fn bypass_verification(response: SignedResponse) -> VerifiedResponse {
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
    signed: SignedResponse,
    binding: RequestBinding,
    origin: VerifiedPeer,
}
impl VerifiedResponse {
    pub fn response(&self) -> &PeerResponse {
        &self.signed.response
    }
    pub fn signed(&self) -> &SignedResponse {
        &self.signed
    }
    pub fn binding(&self) -> &RequestBinding {
        &self.binding
    }
    pub fn origin(&self) -> &VerifiedPeer {
        &self.origin
    }
    pub fn into_signed(self) -> SignedResponse {
        self.signed
    }
}

#[cfg(test)]
thread_local! {
    /// Envelope verifications run on this thread, for verify-once regression tests.
    pub(crate) static ENVELOPE_VERIFICATIONS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

impl Forwarding {
    /// Retain the locally emitted request for verification at the transport boundary.
    /// Response verification still authenticates the original signature and path.
    pub(crate) fn outbound_binding(&self, request: &SignedRequest) -> Result<RequestBinding> {
        let original = &request.authentication.original;
        if node_field(&original.head, "racer-signer")? != *self.signatures.node() {
            return Err(Error::Unauthorized);
        }
        let route = RouteState::from_budget(&self.signatures.ctx().clock, &request.request.route)?;
        Ok(RequestBinding {
            original: original.clone(),
            deadline: route.deadline,
            path: [self.signatures.node().clone(), receiver(&original.head)?],
        })
    }
    /// Synchronous signing and verification facade. Async production use requires
    /// `with_crypto`; only unit fixtures may execute async work inline.
    pub fn new(signatures: Rc<Signatures>) -> Self {
        Self {
            signatures,
            crypto: None,
        }
    }
    /// Use the worker's existing bounded crypto helper for envelope verification.
    pub fn with_crypto(
        signatures: Rc<Signatures>,
        crypto: Rc<crate::security::CryptoClient>,
    ) -> Self {
        Self {
            signatures,
            crypto: Some(crypto),
        }
    }
    async fn verify_envelope(
        &self,
        input: EnvelopeInput,
        scope: &crate::runtime::RequestScope,
    ) -> Result<EnvelopeOutput> {
        #[cfg(test)]
        ENVELOPE_VERIFICATIONS.with(|count| count.set(count.get() + 1));
        let (keys, certificates) = self.signatures.for_offload();
        let job = Box::new(EnvelopeJob {
            keys,
            certificates,
            ctx: self.signatures.ctx().clone(),
            input,
        });
        let output = if let Some(crypto) = &self.crypto {
            crypto.verify_envelope(job, scope).await?
        } else {
            #[cfg(not(test))]
            return Err(Error::InvalidConfiguration);
            #[cfg(test)]
            match job.verify(scope) {
                crate::security::CryptoOutcome::Completed(output) => output,
                crate::security::CryptoOutcome::Failed { error, .. } => return Err(error),
            }
        };
        match output {
            crate::security::CryptoOutput::EnvelopeVerified(output) => Ok(*output),
            _ => Err(Error::Internal),
        }
    }
    /// Verify the complete request off-lane, retaining its charged input until reap.
    pub async fn verify_request_async(
        &self,
        request: SignedRequest,
        scope: &crate::runtime::RequestScope,
    ) -> Result<VerifiedRequest> {
        match self
            .verify_envelope(EnvelopeInput::Request(request), scope)
            .await?
        {
            EnvelopeOutput::Request(request) => Ok(request),
            _ => Err(Error::Internal),
        }
    }
    /// Verify response authority and every reverse hop on the crypto helper.
    pub async fn verify_response_async(
        &self,
        response: SignedResponse,
        request: &RequestBinding,
        scope: &crate::runtime::RequestScope,
    ) -> Result<VerifiedResponse> {
        match self
            .verify_envelope(EnvelopeInput::Response(response, request.clone()), scope)
            .await?
        {
            EnvelopeOutput::Response(response) => Ok(response),
            _ => Err(Error::Internal),
        }
    }
    /// Encode and sign a fresh local attempt to the route destination, retaining
    /// request-binding context for its eventual response.
    pub fn sign_request(&self, request: PeerRequest) -> Result<(SignedRequest, RequestBinding)> {
        let next = request.route.destination.clone();
        let route = RouteState::from_budget(&self.signatures.ctx().clock, &request.route)?;
        if route.deadline <= protocol::millis(self.signatures.ctx().clock.wall_now())? {
            return Err(Error::DeadlineExceeded);
        }
        if next == *self.signatures.node() {
            return Err(Error::InvalidRequest);
        }
        let mut head = protocol::request_head(&self.signatures.ctx().clock, &request)?;
        push(&mut head, "racer-receiver", &next.0);
        let original = Arc::new(self.signatures.sign(head)?);
        let binding = RequestBinding {
            original: original.clone(),
            deadline: route.deadline,
            path: [self.signatures.node().clone(), next],
        };
        Ok((
            SignedRequest {
                authentication: ForwardedHead { original },
                request,
            },
            binding,
        ))
    }
    /// Verify the original proof, identity, logical-field agreement, and that
    /// this node is the destination. Socket admission must precede this call.
    pub fn verify_request(&self, request: SignedRequest) -> Result<VerifiedRequest> {
        let (binding, origin) = self.verify_request_parts(&request)?;
        Ok(VerifiedRequest {
            signed: request,
            binding,
            origin,
        })
    }
    fn verify_request_parts(
        &self,
        request: &SignedRequest,
    ) -> Result<(RequestBinding, VerifiedPeer)> {
        let original = &request.authentication.original;
        let origin = self.signatures.verify_historical(original)?;
        protocol::agrees(
            &original.head,
            &protocol::request_head(&self.signatures.ctx().clock, &request.request)?,
            true,
        )?;
        let route = RouteState::from_head(&original.head)?;
        if field(&original.head, "racer-mode")? == "copy" && route.attempts != 0 {
            return Err(Error::Unauthorized);
        }
        if route != RouteState::from_budget(&self.signatures.ctx().clock, &request.request.route)?
            || route.destination() != self.signatures.node()
            || receiver(&original.head)? != *self.signatures.node()
            || origin.node() == self.signatures.node()
        {
            return Err(Error::Unauthorized);
        }
        if route.deadline <= protocol::millis(self.signatures.ctx().clock.wall_now())? {
            return Err(Error::DeadlineExceeded);
        }
        let binding = RequestBinding {
            original: original.clone(),
            path: [origin.node().clone(), self.signatures.node().clone()],
            deadline: route.deadline,
        };
        Ok((binding, origin))
    }
    /// Sign all local outcomes, including misses/errors, against the exact request.
    pub fn sign_response(
        &self,
        request: &RequestBinding,
        response: PeerResponse,
    ) -> Result<SignedResponse> {
        check_request_deadline(request, &self.signatures.ctx().clock)?;
        // A retained subscription must not outlive retired request keys/trust.
        self.signatures.verify_retained_request(request)?;
        if request.path[1] != *self.signatures.node() {
            return Err(Error::Unauthorized);
        }
        let mut head =
            protocol::response_head(&response, &signed_digest(&request.original)?, &request.path)?;
        check_grant_deadline(&head, request)?;
        response_matches(&head, &request.original.head, &self.signatures.ctx().clock)?;
        response_authority(&head, &request.original.head, self.signatures.node())?;
        push(&mut head, "racer-receiver", &request.path[0].0);
        let original = Arc::new(self.signatures.sign(head)?);
        Ok(SignedResponse {
            authentication: ForwardedHead { original },
            response,
        })
    }
    /// Verify the original proof, identity and signed logical fields, then check response correlation against the supplied outstanding attempt.
    /// A request ID alone is not sufficient; the original signature binds identity,
    /// operation, membership, attempt, and freshness without hashing page bytes.
    ///
    /// ```compile_fail
    /// use racer::{peer::protocol::SignedResponse, peer::forwarding::Forwarding};
    /// fn unbound_response(auth: &Forwarding, response: SignedResponse) {
    ///     auth.verify_response(response);
    /// }
    /// ```
    pub fn verify_response(
        &self,
        response: SignedResponse,
        request: &RequestBinding,
    ) -> Result<VerifiedResponse> {
        let origin = self.verify_response_parts(&response, request)?;
        Ok(Self::finish_response(response, request, origin))
    }
    fn verify_response_parts(
        &self,
        response: &SignedResponse,
        request: &RequestBinding,
    ) -> Result<VerifiedPeer> {
        let path = protocol::decode_nodes(
            field(
                &response.authentication.original.head,
                "racer-response-path",
            )?
            .as_bytes(),
        )?;
        let expected = protocol::response_head(
            &response.response,
            &signed_digest(&request.original)?,
            &path,
        )?;
        self.verify_response_head(&response.authentication, &expected, request)
    }
    fn finish_response(
        mut response: SignedResponse,
        request: &RequestBinding,
        origin: VerifiedPeer,
    ) -> VerifiedResponse {
        // Diagnostic context belongs to this received lease, never its shared bytes.
        // Extraction cannot change the verified response's delivery behavior.
        let provenance = (|| {
            let id = |name| -> Result<[u8; 16]> {
                protocol::decode_binary(field(&request.original.head, name)?.as_bytes())?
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
        match &mut response.response {
            PeerResponse::Page { ciphertext, .. } | PeerResponse::Selected { ciphertext, .. } => {
                ciphertext.provenance = provenance;
            }
            _ => {}
        }
        VerifiedResponse {
            signed: response,
            binding: request.clone(),
            origin,
        }
    }

    fn verify_response_head(
        &self,
        auth: &ForwardedHead,
        expected: &MessageHead,
        request: &RequestBinding,
    ) -> Result<VerifiedPeer> {
        check_request_deadline(request, &self.signatures.ctx().clock)?;
        self.signatures.verify_retained_request(request)?;
        check_grant_deadline(&auth.original.head, request)?;
        let origin = self.signatures.verify_historical(&auth.original)?;
        let path =
            protocol::decode_nodes(field(&auth.original.head, "racer-response-path")?.as_bytes())?;
        if path != request.path
            || path[1] != *origin.node()
            || path[0] != *self.signatures.node()
            || receiver(&auth.original.head)? != *self.signatures.node()
        {
            return Err(Error::Unauthorized);
        }
        protocol::agrees(&auth.original.head, expected, false)?;
        if protocol::decode_binary(field(&auth.original.head, "racer-request-binding")?.as_bytes())?
            != signed_digest(&request.original)?
        {
            return Err(Error::Unauthorized);
        }
        response_matches(
            &auth.original.head,
            &request.original.head,
            &self.signatures.ctx().clock,
        )?;
        response_authority(&auth.original.head, &request.original.head, origin.node())?;
        Ok(origin)
    }
}
#[derive(PartialEq, Eq)]
struct RouteState(peer_wire::forwarding::RouteState);

impl std::ops::Deref for RouteState {
    type Target = peer_wire::forwarding::RouteState;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl RouteState {
    fn from_budget(clock: &racer_io::Clock, budget: &RouteBudget) -> Result<Self> {
        let mut head = MessageHead {
            start: StartLine::Response { status: 200 },
            headers: Vec::new(),
        };
        protocol::route_headers(clock, &mut head, budget)?;
        Self::from_head(&head)
    }
    fn from_head(head: &MessageHead) -> Result<Self> {
        peer_wire::forwarding::RouteState::from_head(head)
            .map(Self)
            .map_err(Into::into)
    }
}
use racer_core::route;
fn response_matches(
    response: &MessageHead,
    request: &MessageHead,
    clock: &racer_io::Clock,
) -> Result<()> {
    let outcome = field(response, "racer-outcome")?;
    if outcome == "selected" {
        if field(request, "racer-operation")? != "subscribe" {
            return Err(Error::Unauthorized);
        }
        for name in [
            "racer-cache",
            "racer-key",
            "racer-etag",
            "racer-subscription",
            "racer-subscription-sequence",
        ] {
            if field(response, name)? != field(request, name)? {
                return Err(Error::Unauthorized);
            }
        }
        let requester = node_field(request, "racer-signer")?;
        if !crate::peer::protocol::demand(request)?.contains(number(response, "racer-page")?)
            || !route::grant_membership_ok(
                number(response, "racer-grant-membership")?,
                number(request, "racer-route-membership")?,
            )
            || !route::grant_receiver_ok(&requester, &node_field(response, "racer-grant-receiver")?)
            || !route::grant_deadline_ok(
                number(response, "racer-grant-deadline")?,
                number(request, "racer-route-deadline")?,
                // Read the clock only when the route bound holds, as before.
                if number(response, "racer-grant-deadline")?
                    > number(request, "racer-route-deadline")?
                {
                    u64::MAX
                } else {
                    protocol::millis(clock.wall_now())?
                },
            )
            || !route::page_budget_ok(
                number(response, "racer-page-budget")?,
                number(request, "racer-page-budget")?,
            )
            || !route::byte_budget_ok(
                number(response, "racer-byte-budget")?,
                number(response, "racer-ciphertext-length")?,
                number(request, "racer-byte-budget")?,
            )
        {
            return Err(Error::Unauthorized);
        }
        // A granted flight count answers exactly a request that asked for one,
        // and never exceeds what was asked.
        let granted = protocol::subscription_flights(response)?;
        let requested = protocol::subscription_flights(request)?;
        if !route::flights_ok(granted, requested) {
            return Err(Error::Unauthorized);
        }
        return Ok(());
    }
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
        let pages = protocol::decode_binary(field(request, "racer-prefetch-pages")?.as_bytes())?;
        let results =
            protocol::decode_binary(field(response, "racer-prefetch-results")?.as_bytes())?;
        let probe = field(request, "racer-prefetch-action")? == "probe";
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
    if request.deadline <= protocol::millis(clock.wall_now())? {
        return Err(Error::DeadlineExceeded);
    }
    Ok(())
}
fn check_grant_deadline(head: &MessageHead, request: &RequestBinding) -> Result<()> {
    if field(head, "racer-outcome")? == "selected"
        && number(head, "racer-grant-deadline")? > request.deadline
    {
        return Err(Error::Unauthorized);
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
            placement_cache_bytes: n,
            retained_snapshots: n,
            metadata_entries: n,
            relay_transfers: n,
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
    fn copy_response(response: &SignedResponse) -> SignedResponse {
        SignedResponse {
            authentication: ForwardedHead {
                original: Arc::new(clone_head(&response.authentication.original)),
            },
            response: PeerResponse::Miss,
        }
    }
    mod offload_tests {
        use super::*;
        use crate::security::{CryptoClient, CryptoPort, PageCryptoEngine};
        use std::future::Future;
        use std::num::NonZeroUsize;
        use std::task::{Context, Poll};

        fn pair(signatures: Rc<Signatures>) -> (Forwarding, Rc<CryptoClient>, CryptoPort) {
            let (io, port) = crate::security::pair(WorkerId(0), 1, NonZeroUsize::new(1).unwrap());
            let client = Rc::new(CryptoClient::new(io));
            (
                Forwarding::with_crypto(signatures, client.clone()),
                client,
                port,
            )
        }

        fn complete(env: &racer_io::Env, client: &CryptoClient, port: &mut CryptoPort) {
            let mut cx = Context::from_waker(std::task::Waker::noop());
            let Poll::Ready(Ok(Some(job))) = port.poll_job(&mut cx) else {
                panic!("expected queued verification");
            };
            let caller = std::thread::current().id();
            let ctx = env.ctx.clone();
            let completion = std::thread::spawn(move || {
                assert_ne!(caller, std::thread::current().id());
                PageCryptoEngine::process(job, &ctx)
            })
            .join()
            .unwrap();
            assert!(port.complete(completion).is_ok());
            client.poll_budgeted(1).unwrap();
        }

        fn run<T>(
            env: &racer_io::Env,
            future: impl Future<Output = Result<T>>,
            client: &CryptoClient,
            port: &mut CryptoPort,
        ) -> Result<T> {
            let mut future = std::pin::pin!(future);
            let mut cx = Context::from_waker(std::task::Waker::noop());
            assert!(future.as_mut().poll(&mut cx).is_pending());
            assert_eq!(client.outstanding(), 1);
            complete(env, client, port);
            let Poll::Ready(result) = future.as_mut().poll(&mut cx) else {
                panic!("completion must wake verification");
            };
            assert_eq!(client.outstanding(), 0);
            result
        }

        fn copy_request(env: &racer_io::Env, signed: &SignedRequest) -> SignedRequest {
            let mut logical = request(env, 71);
            logical.route = signed.request.route.clone();
            SignedRequest {
                authentication: ForwardedHead {
                    original: signed.authentication.original.clone(),
                },
                request: logical,
            }
        }

        #[test]
        fn offloaded_strict_signature_rejections_match_inline() {
            let env = racer_io::Env::host();
            let signatures = network(&env, 3);
            let sender = Forwarding::new(signatures[0].clone());
            let (receiver, client, mut port) = pair(signatures[2].clone());
            let scope = request(&env, 71).origin.scope().clone();
            for fault in 0..3 {
                let (mut signed, _) = sender.sign_request(request(&env, 71)).unwrap();
                let mut original = clone_head(&signed.authentication.original);
                match fault {
                    0 => {
                        original.signature[..32].fill(0);
                        original.signature[0] = 1;
                    }
                    1 => original.signature[32..].fill(255),
                    _ => {
                        original.signature.pop();
                    }
                }
                original
                    .head
                    .headers
                    .iter_mut()
                    .find(|h| h.name == "signature")
                    .unwrap()
                    .value =
                    format!("racer=:{}:", protocol::binary(&original.signature)).into_bytes();
                signed.authentication.original = Arc::new(original);
                assert_eq!(
                    receiver.verify_request(copy_request(&env, &signed)).err(),
                    Some(Error::Unauthorized)
                );
                assert_eq!(
                    run(
                        &env,
                        receiver.verify_request_async(signed, &scope),
                        &client,
                        &mut port
                    )
                    .err(),
                    Some(Error::Unauthorized)
                );
            }
        }

        #[test]
        fn offloaded_cancellation_capacity_deadline_and_abandoned_fences() {
            let env = racer_io::Env::host();
            let signatures = network(&env, 3);
            let sender = Forwarding::new(signatures[0].clone());
            let (receiver, client, mut port) = pair(signatures[2].clone());
            let scope = request(&env, 72).origin.scope().clone();
            let make = || sender.sign_request(request(&env, 72)).unwrap().0;
            let mut first = Box::pin(receiver.verify_request_async(make(), &scope));
            let mut cx = Context::from_waker(std::task::Waker::noop());
            assert!(first.as_mut().poll(&mut cx).is_pending());
            let waiting_scope = request(&env, 73).origin.scope().clone();
            let mut waiting = Box::pin(receiver.verify_request_async(make(), &waiting_scope));
            assert!(waiting.as_mut().poll(&mut cx).is_pending());
            let mut overflow = Box::pin(receiver.verify_request_async(make(), &scope));
            assert!(matches!(
                overflow.as_mut().poll(&mut cx),
                Poll::Ready(Err(Error::Overloaded))
            ));
            waiting_scope.cancellation.cancel().unwrap();
            assert!(matches!(
                waiting.as_mut().poll(&mut cx),
                Poll::Ready(Err(Error::Canceled))
            ));
            scope.cancellation.cancel().unwrap();
            assert!(first.as_mut().poll(&mut cx).is_pending());
            assert_eq!(client.outstanding(), 1);
            complete(&env, &client, &mut port);
            assert!(matches!(
                first.as_mut().poll(&mut cx),
                Poll::Ready(Err(Error::Canceled))
            ));
            assert_eq!(client.outstanding(), 0);
            let mut canceled = Box::pin(receiver.verify_request_async(make(), &scope));
            assert!(matches!(
                canceled.as_mut().poll(&mut cx),
                Poll::Ready(Err(Error::Canceled))
            ));
            assert_eq!(client.outstanding(), 0);
            let clock = racer_io::SimClock::new(929);
            let sim_env = clock.ctx(0);
            let env = racer_io::Env::new(env.driver.clone(), sim_env.clone());
            let sim_ctx = sim_env.clone();
            let scope = RequestScope::on(
                &sim_ctx.clock,
                RequestId([74; 16]),
                sim_ctx.clock.now() + Duration::from_secs(1),
            )
            .unwrap();
            let mut expired = Box::pin(receiver.verify_request_async(make(), &scope));
            assert!(expired.as_mut().poll(&mut cx).is_pending());
            clock.advance(Duration::from_secs(2));
            complete(&env, &client, &mut port);
            assert!(matches!(
                expired.as_mut().poll(&mut cx),
                Poll::Ready(Err(Error::DeadlineExceeded))
            ));
            let scope = RequestScope::on(
                &sim_ctx.clock,
                RequestId([75; 16]),
                sim_ctx.clock.now() + Duration::from_secs(30),
            )
            .unwrap();
            let mut abandoned = Box::pin(receiver.verify_request_async(make(), &scope));
            assert!(abandoned.as_mut().poll(&mut cx).is_pending());
            drop(abandoned);
            assert_eq!(client.outstanding(), 1);
            complete(&env, &client, &mut port);
            assert_eq!(client.outstanding(), 0);
            let mut late_cancel = Box::pin(receiver.verify_request_async(make(), &scope));
            assert!(late_cancel.as_mut().poll(&mut cx).is_pending());
            complete(&env, &client, &mut port);
            scope.cancellation.cancel().unwrap();
            assert!(matches!(
                late_cancel.as_mut().poll(&mut cx),
                Poll::Ready(Err(Error::Canceled))
            ));
            assert_eq!(client.outstanding(), 0);
            let scope = RequestScope::on(
                &sim_ctx.clock,
                RequestId([77; 16]),
                sim_ctx.clock.now() + Duration::from_secs(30),
            )
            .unwrap();
            client.close_submissions().unwrap();
            let mut closed = Box::pin(receiver.verify_request_async(make(), &scope));
            assert!(matches!(
                closed.as_mut().poll(&mut cx),
                Poll::Ready(Err(Error::Unavailable))
            ));
        }

        #[test]
        fn offloaded_verification_observes_rotation_after_submission() {
            use crate::test_support::security::{ca, identities, mac_test_keys};
            use racer_wire::control::{BundleGeneration, ClusterId, KeyringBundle};
            let env = racer_io::Env::host();
            // Peer requests carry no cache-key MAC, so only trust root
            // rotation invalidates a submitted verification.
            {
                let retire_roots = true;
                let identities = identities(
                    &env,
                    ClusterId(node(99).0),
                    &[node(0), node(1), node(2)],
                    mac_test_keys,
                );
                let sender = Forwarding::new(identities[0].signatures.clone());
                let (receiver, client, mut port) = pair(identities[2].signatures.clone());
                let scope = request(&env, 76).origin.scope().clone();
                let make = || sender.sign_request(request(&env, 76)).unwrap().0;
                run(
                    &env,
                    receiver.verify_request_async(make(), &scope),
                    &client,
                    &mut port,
                )
                .unwrap();
                let mut future = Box::pin(receiver.verify_request_async(make(), &scope));
                let mut cx = Context::from_waker(std::task::Waker::noop());
                assert!(future.as_mut().poll(&mut cx).is_pending());
                let roots = if retire_roots {
                    vec![ca().0.der().to_vec()]
                } else {
                    (*identities[2].keys.peer_trust_roots().unwrap()).clone()
                };
                identities[2]
                    .keys
                    .install(KeyringBundle {
                        schema_version: racer_wire::control::KEYRING_SCHEMA_VERSION,
                        cluster: ClusterId(node(99).0),
                        generation: BundleGeneration(2),
                        peer_trust_roots: roots,
                        cache_keys: if retire_roots {
                            mac_test_keys()
                        } else {
                            Vec::new()
                        },
                    })
                    .unwrap();
                complete(&env, &client, &mut port);
                let expected = Error::Unauthorized;
                assert!(
                    matches!(future.as_mut().poll(&mut cx), Poll::Ready(Err(error)) if error == expected)
                );
                assert_eq!(client.outstanding(), 0);
            }
        }
    }
    #[test]
    fn retained_request_survives_fresh_window_but_not_deadline_or_forgery() {
        let clock = racer_io::SimClock::new_at(931, Instant::now(), std::time::SystemTime::now());
        let environment = clock.ctx(0);
        let env = racer_io::Env::new(racer_io::Driver::Uring, environment.clone());
        let signatures = network(&env, 3);
        let sender = Forwarding::new(signatures[0].clone());
        let receiver = Forwarding::new(signatures[2].clone());
        let mut logical = request(&env, 44);
        logical.route.deadline.0 = env.ctx.now() + Duration::from_secs(120);
        let (signed, binding) = sender.sign_request(logical).unwrap();
        let admitted = receiver.verify_request(signed).unwrap();
        clock.advance(Duration::from_secs(61));
        assert!(matches!(
            signatures[2].verify_historical(&binding.original),
            Err(Error::Replay)
        ));
        let response = receiver
            .sign_response(admitted.binding(), PeerResponse::Miss)
            .unwrap();
        let mut forged = binding.clone();
        let mut proof = clone_head(&forged.original);
        proof.signature[0] ^= 1;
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
        let wall = env.ctx.clock.wall_now();
        clock.set_wall_time(wall - Duration::from_secs(67));
        assert!(matches!(
            signatures[2].verify_retained_request(admitted.binding()),
            Err(Error::Replay)
        ));
        clock.set_wall_time(wall);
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
            receiver.sign_response(admitted.binding(), PeerResponse::Miss),
            Err(Error::DeadlineExceeded)
        ));
        assert!(matches!(
            sender.verify_response(response, &binding),
            Err(Error::DeadlineExceeded)
        ));
    }

    #[test]
    fn every_signed_request_field_must_agree_with_the_logical_request() {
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
            // otherwise well-formed, validly signed disagreement must fail ingress.
            if let Ok(original) = signatures[0].sign(head) {
                assert!(
                    receiver
                        .verify_request(SignedRequest {
                            authentication: ForwardedHead {
                                original: Arc::new(original)
                            },
                            request: logical,
                        })
                        .is_err(),
                    "accepted signed logical disagreement {}",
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
        assert!(sender.sign_request(zero).is_err());
        for (name, value) in [
            ("racer-route-membership", "0".to_owned()),
            ("racer-route-request", protocol::binary(&[1; 15])),
            ("racer-route-attempt", protocol::binary(&[2; 17])),
        ] {
            let logical = request(&env, 1);
            let mut head = protocol::request_head(&env.ctx.clock, &logical).unwrap();
            head.headers
                .iter_mut()
                .find(|h| h.name == name)
                .unwrap()
                .value = value.into_bytes();
            push(&mut head, "racer-receiver", node(1).0);
            let original = signatures[0].sign(head).unwrap();
            assert!(
                receiver
                    .verify_request(SignedRequest {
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
    fn every_negative_outcome_is_signed_and_bound_to_the_exact_attempt() {
        let env = racer_io::Env::host();
        let signatures = network(&env, 3);
        let sender = Forwarding::new(signatures[0].clone());
        let receiver = Forwarding::new(signatures[2].clone());
        let (signed, binding) = sender.sign_request(request(&env, 1)).unwrap();
        // A distinct attempt has a distinct signed binding. Session ordering
        // distinguishes repeated transport sends of an identical historical proof.
        let (_, other) = sender.sign_request(request(&env, 2)).unwrap();
        let admitted = receiver.verify_request(signed).unwrap();
        for outcome in [
            PeerResponse::Miss,
            PeerResponse::VersionUnavailable,
            PeerResponse::Unavailable,
            PeerResponse::Overloaded,
            PeerResponse::OriginRejected,
            PeerResponse::OriginForbidden,
        ] {
            let signed = receiver.sign_response(admitted.binding(), outcome).unwrap();
            // An authentic response cannot substitute for another signed attempt.
            let substituted = SignedResponse {
                authentication: ForwardedHead {
                    original: signed.authentication.original.clone(),
                },
                response: match &signed.response {
                    PeerResponse::Miss => PeerResponse::Miss,
                    PeerResponse::VersionUnavailable => PeerResponse::VersionUnavailable,
                    PeerResponse::Unavailable => PeerResponse::Unavailable,
                    PeerResponse::Overloaded => PeerResponse::Overloaded,
                    PeerResponse::OriginForbidden => PeerResponse::OriginForbidden,
                    _ => PeerResponse::OriginRejected,
                },
            };
            assert!(sender.verify_response(substituted, &other).is_err());
            sender.verify_response(signed, &binding).unwrap();
        }
    }
    #[test]
    fn signed_attempt_ceiling_survives_decode_and_rejects_tamper_and_hop_refills() {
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
            assert!(RouteState::from_head(&head).is_err());
        }
        let mut maximum = acquire(9);
        maximum.route.remaining_attempts = u32::MAX;
        let (maximum, _) = f[0].sign_request(maximum).unwrap();
        assert_eq!(
            f[1].verify_request(maximum)
                .unwrap()
                .request()
                .route
                .remaining_attempts,
            u32::MAX
        );
        let (mut tampered, _) = f[0].sign_request(acquire(10)).unwrap();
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
        let (outbound, _) = f[0].sign_request(logical).unwrap();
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
        assert!(f[0].sign_request(copy).is_err());
        // A correctly signed CopyOnly original cannot carry credits.
        let mut copy = request(&env, 12);
        let mut original_head = protocol::request_head(&env.ctx.clock, &copy).unwrap();
        original_head
            .headers
            .iter_mut()
            .find(|h| h.name == "racer-route-attempts")
            .unwrap()
            .value = b"7".to_vec();
        push(&mut original_head, "racer-receiver", &node(1).0);
        let original = Arc::new(signatures[0].sign(original_head).unwrap());
        copy.route.remaining_attempts = 7;
        assert!(
            f[1].verify_request(SignedRequest {
                authentication: ForwardedHead { original },
                request: copy
            })
            .is_err()
        );
    }

    #[test]
    fn origin_forbidden_is_signed_403_and_cannot_substitute_rejected_401() {
        let env = racer_io::Env::host();
        let signatures = network(&env, 3);
        let sender = Forwarding::new(signatures[0].clone());
        let receiver = Forwarding::new(signatures[2].clone());
        let (signed, binding) = sender.sign_request(request(&env, 14)).unwrap();
        let admitted = receiver.verify_request(signed).unwrap();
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
            let reply = receiver.sign_response(admitted.binding(), outcome).unwrap();
            assert!(
                matches!(reply.authentication.original.head.start,StartLine::Response{status:s} if s==status)
            );
            let bad = SignedResponse {
                authentication: ForwardedHead {
                    original: reply.authentication.original.clone(),
                },
                response: substitute,
            };
            assert!(sender.verify_response(bad, &binding).is_err());
            let mut bad_head = clone_head(&reply.authentication.original);
            bad_head.head.start = StartLine::Response { status: 200 };
            let bad = SignedResponse {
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
    /// authorization, and a 256-page prefetch list) fits `MAX_SIGNED_HEAD`, and
    /// nine such proofs with the most chains one message can attach and the outer
    /// session fields fit `MAX_ENVELOPE_HEAD`.
    #[test]
    fn maximum_request_proof_and_envelope_fit_their_limits() {
        use crate::peer::protocol::{MAX_ENVELOPE_HEAD, MAX_SIGNED_HEAD, encode_envelope};
        let env = racer_io::Env::host();
        let signatures = network(&env, 2);
        let forwarding = Forwarding::new(signatures[0].clone());
        let mut request = prefetch_request(
            &env,
            31,
            crate::peer::protocol::PrefetchAction::Fill {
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
        let (signed, _) = forwarding.sign_request(request).unwrap();
        let codec = crate::http::Codec::new(MAX_ENVELOPE_HEAD);
        let proof = codec
            .encode_head(&signed.authentication.original.head)
            .unwrap()
            .len();
        assert!(
            proof > 22 * 1024,
            "fixture reaches the documented size: {proof}"
        );
        assert!(proof <= MAX_SIGNED_HEAD, "{proof} > {MAX_SIGNED_HEAD}");

        let original = &signed.authentication.original;
        let auth = ForwardedHead {
            original: original.clone(),
        };
        let mut head = encode_envelope(&auth, false, 0).unwrap();
        head.headers
            .retain(|h| !h.name.eq_ignore_ascii_case("racer-proof-signers"));
        push(&mut head, "racer-receiver", &node(1).0);
        push(&mut head, "racer-session", protocol::binary(&[0; 32]));
        push(&mut head, "racer-direction", 0);
        push(&mut head, "racer-sequence", u64::MAX);
        push(
            &mut head,
            "racer-chains",
            "A".repeat(peer_wire::MAX_CHAINS_FIELD),
        );
        let outer = signatures[0].sign_fields(head).unwrap().head;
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
        use crate::peer::protocol::decode_envelope;
        use crate::peer::protocol::encode_envelope;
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
        for (id, action, good, wrong) in [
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
            let (signed, binding) = f[0]
                .sign_request(prefetch_request(&env, id, action.clone()))
                .unwrap();
            let scope = signed.request.origin.scope().clone();
            let (auth, _) = decode_envelope(
                encode_envelope(&signed.authentication, false, 0).unwrap(),
                false,
                &peer_wire::test_util::AnyChain,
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
            let admitted = f[1].verify_request(signed).unwrap();
            let expected = match &good {
                PeerResponse::Prefetch(results) => results.clone(),
                _ => unreachable!(),
            };
            let response = f[1].sign_response(admitted.binding(), good).unwrap();
            let verified = f[0].verify_response(response, &binding).unwrap();
            match verified.response() {
                PeerResponse::Prefetch(results) => assert_eq!(results, &expected),
                _ => panic!("results changed"),
            }
            assert!(
                f[1].sign_response(admitted.binding(), wrong)
                    .ok()
                    .is_none_or(|response| f[0].verify_response(response, &binding).is_err()),
                "results that do not answer the request accepted"
            );
            // Whole-operation refusals stay request-bound.
            let response = f[1]
                .sign_response(admitted.binding(), PeerResponse::Overloaded)
                .unwrap();
            f[0].verify_response(response, &binding).unwrap();
        }
        // Prefetch results are not valid answers to a data request.
        let mut data = request(&env, 25);
        data.route.destination = node(1);
        let (signed, binding) = f[0].sign_request(data).unwrap();
        let admitted = f[1].verify_request(signed).unwrap();
        assert!(
            f[1].sign_response(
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
        let (signed, _) = sender
            .sign_request(prefetch_request(&env, 32, prefetch_fill(vec![1, 4])))
            .unwrap();
        let scope = signed.request.origin.scope().clone();
        let decode = |change: &dyn Fn(&mut Vec<http1::Header>)| {
            let mut head = clone_head(&signed.authentication.original);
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
            crate::peer::protocol::binary(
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
        let (signed, _) = sender
            .sign_request(prefetch_request(&env, 32, fill(vec![0, 2])))
            .unwrap();
        let scope = signed.request.origin.scope().clone();
        let decoded = codec
            .request(
                ForwardedHead {
                    original: Arc::new(clone_head(&signed.authentication.original)),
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
    fn signed_round_trip_response_substitution_and_replay() {
        let env = racer_io::Env::host();
        let signatures = network(&env, 3);
        let f: Vec<_> = signatures
            .iter()
            .map(|s| Forwarding::new(s.clone()))
            .collect();
        let (outbound, binding) = f[0].sign_request(request(&env, 1)).unwrap();
        // Only the signed destination admits the request.
        assert!(
            f[1].verify_request(SignedRequest {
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
            .sign_response(destination.binding(), PeerResponse::Miss)
            .unwrap();
        let mut substituted = copy_response(&response);
        substituted.response = PeerResponse::Overloaded;
        assert!(f[0].verify_response(substituted, &binding).is_err());
        let (_, other) = f[0].sign_request(request(&env, 9)).unwrap();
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
        let (signed, binding) = a.sign_request(request).unwrap();
        let admitted = b.verify_request(signed).unwrap();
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
            .sign_response(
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
            let tampered = SignedResponse {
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
    fn validly_signed_page_must_match_the_requested_version_and_page() {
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
        let (_, binding) = sender.sign_request(local).unwrap();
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
                &signed_digest(&binding.original).unwrap(),
                &[node(0), node(2)],
            )
            .unwrap();
            push(&mut head, "racer-receiver", node(0).0);
            let signed = SignedResponse {
                authentication: ForwardedHead {
                    original: Arc::new(signatures[2].sign(head).unwrap()),
                },
                response,
            };
            assert!(sender.verify_response(signed, &binding).is_err());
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
            let (mut signed, _) = f[0].sign_request(request(&env, 1)).unwrap();
            match change {
                0 => {
                    if let Operation::Metadata { mode, .. } = &mut signed.request.operation {
                        *mode = FetchMode::Acquire;
                    }
                }
                1 => signed.request.origin.metadata = None,
                2 => {
                    signed
                        .request
                        .origin
                        .authorization
                        .as_mut()
                        .unwrap()
                        .ciphertext[0] ^= 1
                }
                3 => {
                    signed
                        .request
                        .origin
                        .authorization
                        .as_mut()
                        .unwrap()
                        .nonce
                        .0[0] ^= 1
                }
                4 => {
                    signed
                        .request
                        .origin
                        .authorization
                        .as_mut()
                        .unwrap()
                        .key_id
                        .0[0] ^= 1
                }
                5 => signed.request.route.membership.0 += 1,
                6 => signed.request.route.remaining_attempts += 1,
                7 => signed.request.route.deadline.0 += Duration::from_secs(1),
                8 => {
                    if let Operation::Metadata { selector, .. } = &mut signed.request.operation {
                        *selector = MetadataSelector::Fresh;
                    }
                }
                _ => signed.request.origin.object.key.0[0] ^= 1,
            }
            assert!(
                f[1].verify_request(signed).is_err(),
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
        let (signed, _) = f[0].sign_request(request(&env, 1)).unwrap();
        let admitted = f[2].verify_request(signed).unwrap();
        let good = ObjectMetadata {
            content_type: Some(crate::model::ContentType::parse(b"text/plain").unwrap()),
            version: ObjectVersion {
                object: admitted.request().origin.object.clone(),
                etag: StrongEtag::parse(b"\"version\"").unwrap(),
            },
            length: 20,
            expires_at: ExpiresAt::test_time(std::time::SystemTime::now()),
        };
        f[2].sign_response(admitted.binding(), PeerResponse::Metadata(good.clone()))
            .unwrap();
        let (signed, binding) = f[0].sign_request(request(&env, 2)).unwrap();
        let admitted_typed = f[2].verify_request(signed).unwrap();
        let mut signed = f[2]
            .sign_response(
                admitted_typed.binding(),
                PeerResponse::Metadata(good.clone()),
            )
            .unwrap();
        assert_eq!(
            protocol::field(
                &signed.authentication.original.head,
                "racer-metadata-version"
            )
            .unwrap(),
            "1"
        );
        assert_eq!(
            protocol::field(&signed.authentication.original.head, "content-length").unwrap(),
            "0"
        );
        if let PeerResponse::Metadata(metadata) = &mut signed.response {
            metadata.content_type = Some(crate::model::ContentType::parse(b"text/html").unwrap());
        }
        assert!(
            f[0].verify_response(signed, &binding).is_err(),
            "MIME metadata is covered by signed agreement"
        );
        let mut bad = good.clone();
        bad.version.etag = StrongEtag::parse(b"\"other\"").unwrap();
        assert!(
            f[2].sign_response(admitted.binding(), PeerResponse::Metadata(bad))
                .is_err()
        );
        let mut bad = good;
        bad.version.object.key.0[0] ^= 1;
        assert!(
            f[2].sign_response(admitted.binding(), PeerResponse::Metadata(bad))
                .is_err()
        );
    }
    #[test]
    fn deadline_roundtrip_and_verified_mailbox_ownership() {
        let env = racer_io::Env::host();
        let deadline = racer_io::deadline::Deadline(Instant::now() + Duration::from_secs(20));
        let value = protocol::encode_deadline(&env.ctx.clock, deadline).unwrap();
        let decoded = protocol::decode_deadline(&env.ctx.clock, value).unwrap();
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
