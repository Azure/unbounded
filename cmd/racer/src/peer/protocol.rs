//! Authenticated peer operations and canonical encoding/decoding with charged ownership.
//! Binary fields use padded standard base64, integers minimal decimal, and keys
//! lowercase hex. Encoders never include page bytes; transports preserve authenticated heads.

use crate::admission::AdmissionPolicy;
use crate::admission::ResourceClass;
use crate::error::Error;
use crate::error::Result;
#[cfg(test)]
use crate::http::Codec;
use crate::memory::BufferPool;
use crate::memory::CiphertextPage;
use crate::model::ExpiresAt;
use crate::model::MetadataSelector;
use crate::model::Nonce;
use crate::model::ObjectMetadata;
use crate::model::PageEnvelope;
use crate::model::*;
use crate::peer::forwarding::ForwardedHead;
use crate::runtime::RequestScope;
use crate::security::EncryptedAuthorization;
use crate::security::OpaqueMetadata;
use crate::security::PeerOriginContext;
use crate::topology::RouteBudget;
#[cfg(test)]
use base64::Engine;
#[cfg(test)]
use base64::engine::general_purpose::STANDARD;
#[cfg(test)]
use http1::Header;
use http1::MessageHead;
use http1::StartLine;
#[cfg(test)]
use peer_wire::accept;
#[cfg(test)]
use peer_wire::connect;
use peer_wire::decode_binary;
#[cfg(test)]
use peer_wire::decode_envelope;
use peer_wire::decode_nodes;
#[cfg(test)]
use peer_wire::decode_proof;
#[cfg(test)]
use peer_wire::encode_envelope;
#[cfg(test)]
use peer_wire::encode_proof;
use peer_wire::field;
use peer_wire::node_field;
use peer_wire::nodes;
use peer_wire::number;
#[cfg(test)]
use peer_wire::test_util::{random, signature_base, signature_input, transcript};
use peer_wire::uuid;
use racer_io::deadline::Deadline;
use racer_wire::control::CacheId;
use racer_wire::control::KeyId;
use racer_wire::control::MembershipVersion;
use racer_wire::control::NodeId;
use std::rc::Rc;
#[cfg(test)]
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;
#[cfg(test)]
use std::time::UNIX_EPOCH;

pub enum FetchMode {
    CopyOnly,
    Acquire,
    /// A silence ping (`racer_core::liveness`): the requester asks whether the
    /// receiver answers at all. Page requests only, with no origin credentials
    /// and no remote attempts; the receiver never sends a body or acquires,
    /// and answers `Miss` at once without looking at its cache or flights, so
    /// the answer never waits on work.
    Ping,
}

pub use peer_wire::AuthenticatedHead;
/// Retained HTTP provenance and exclusively socket-owned ordered sessions.
pub use peer_wire::Signatures;
pub use peer_wire::VerifiedHead;

impl From<peer_wire::Error> for Error {
    fn from(error: peer_wire::Error) -> Self {
        match error {
            peer_wire::Error::InvalidRequest => Self::InvalidRequest,
            peer_wire::Error::HeaderTooLarge => Self::HeaderTooLarge,
            peer_wire::Error::Unauthorized => Self::Unauthorized,
            peer_wire::Error::Replay => Self::Replay,
            peer_wire::Error::DeadlineExceeded => Self::DeadlineExceeded,
            peer_wire::Error::HopBudgetExhausted => Self::HopBudgetExhausted,
            peer_wire::Error::Unavailable => Self::Unavailable,
            peer_wire::Error::Identity(error) => error.into(),
            peer_wire::Error::Runtime(error) => error.into(),
        }
    }
}
/// Never cloned, reset, or detached from its socket. Idle pooling moves this value.
pub use peer_wire::Session;
#[cfg(test)]
pub(crate) use peer_wire::is_auth_field;

pub enum Operation {
    Page {
        page: PageId,
        mode: FetchMode,
    },
    Metadata {
        object: ObjectId,
        selector: MetadataSelector,
        mode: FetchMode,
    },
    /// Prefetch fill or residency probe sent directly to the pages' rank-0
    /// owner. Carries no lease: the owner persists normally, without holds.
    Prefetch {
        version: ObjectVersion,
        action: PrefetchAction,
    },
}

/// One `prefetch` peer action. Pages are ascending, unique, 1..=256 entries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrefetchAction {
    /// Fill missing pages onto the owner's disk. `length` and `content_type`
    /// are the requester's admitted immutable metadata; the owner refuses a
    /// copy that disagrees.
    Fill {
        pages: Vec<u64>,
        length: u64,
        content_type: Option<crate::model::ContentType>,
        priority: racer_core::prefetch::Priority,
        /// Page size the requester cut `pages` at; the owner refuses another.
        page_size: crate::model::PageSize,
    },
    /// Report which pages are resident, without filling.
    Probe { pages: Vec<u64> },
    /// Fill and hard-pin pages on the owner's disk for `prefill`.
    PinFill {
        prefill: racer_wire::control::PrefillId,
        pages: Vec<u64>,
        length: u64,
        content_type: Option<crate::model::ContentType>,
        priority: racer_core::prefetch::Priority,
        page_size: crate::model::PageSize,
    },
    /// Report which pages are resident and pinned for `prefill`.
    PinProbe {
        prefill: racer_wire::control::PrefillId,
        pages: Vec<u64>,
    },
}

impl PrefetchAction {
    fn name(&self) -> &'static str {
        match self {
            Self::Fill { .. } => "fill",
            Self::Probe { .. } => "probe",
            Self::PinFill { .. } => "pin-fill",
            Self::PinProbe { .. } => "pin-probe",
        }
    }

    /// The requested pages.
    pub fn pages(&self) -> &[u64] {
        match self {
            Self::Fill { pages, .. }
            | Self::Probe { pages }
            | Self::PinFill { pages, .. }
            | Self::PinProbe { pages, .. } => pages,
        }
    }

    pub fn is_probe(&self) -> bool {
        matches!(self, Self::Probe { .. } | Self::PinProbe { .. })
    }
}

/// Every filled page, cut at `size`, must exist in a nonempty object.
fn prefetch_fill_in_range(pages: &[u64], length: u64, size: crate::model::PageSize) -> bool {
    pages.last().is_some_and(|last| {
        last.checked_mul(size.get())
            .is_some_and(|start| start < length)
    })
}
/// Locally constructed operation, not evidence of authenticated ingress.
pub struct PeerRequest {
    pub operation: Operation,
    pub origin: PeerOriginContext,
    pub route: RouteBudget,
}
/// Unsigned local result. Transport must authenticate it against the admitted request.
/// The payload-generic shape and its `kind` live in racer-core.
pub type PeerResponse = racer_core::read::PeerResponse<CiphertextPage>;

/// Owned, unverified wire input/output. The original and all forwarding signatures
/// travel with the operation, including opaque encrypted origin credentials.
/// Verification must check that the operation and effective route agree with the
/// original authenticated fields and the complete forwarding chain before admitting work.
pub struct AuthenticatedRequest {
    pub authentication: ForwardedHead,
    pub request: PeerRequest,
}
/// Owned, unverified wire response, including authenticated misses and errors. A relay
/// preserves both the original head and ciphertext; it never decrypts the body.
/// Verification checks logical response fields against the authenticated head and binds
/// them to the outstanding request. Page bodies are neither authenticated nor hashed.
pub struct AuthenticatedResponse {
    pub authentication: ForwardedHead,
    pub response: PeerResponse,
}
pub use peer_wire::{
    MAX_ENVELOPE_HEAD, MAX_HEAD, MAX_PROOF_HEAD, PROFILE, REQUEST_TARGET, VERSION,
};
/// Per-worker progress floor: retained inbound/outbound envelopes, decoded context,
/// signing/encoding scratch and simultaneous receive/send staging during an exchange.
/// Runtime admission still rejects concurrent work when this shared budget is full.
pub const MIN_REQUEST_CONTEXT_BYTES: usize = 8 * MAX_ENVELOPE_HEAD;

// The profile's opaque payload cap must track the application's page contract.
const _: () = assert!(peer_wire::MAX_BODY == PAGE_BYTES as usize + 16);

/// Infallible wire formatting needs no application error adapter.
pub use peer_wire::{binary, push, push_binary};

/// Stable environment clock mapping. Decode wire deadlines with
/// `peer_wire::decode_deadline`, never reconstruct them from a new relative
/// timeout at each hop.
///
/// Deadlines farther than [`MAX_WIRE_DEADLINE_HORIZON`] from now are clamped:
/// an untimed scope's placeholder deadline (about a century out) must never
/// grant a peer unbounded authority.
pub fn encode_deadline(clock: &racer_io::Clock, deadline: Deadline) -> Result<u64> {
    peer_wire::encode_deadline(clock, clamp_wire_deadline(deadline, clock.now()).0)
        .map_err(Into::into)
}
/// Longest deadline horizon ever placed on the wire.
pub const MAX_WIRE_DEADLINE_HORIZON: Duration = Duration::from_secs(24 * 3600);
fn clamp_wire_deadline(deadline: Deadline, now: Instant) -> Deadline {
    match now.checked_add(MAX_WIRE_DEADLINE_HORIZON) {
        Some(bound) if deadline.0 > bound => Deadline(bound),
        _ => deadline,
    }
}
fn object_fields(head: &mut MessageHead, object: &ObjectId) -> Result<()> {
    uuid(&object.cache.0)?;
    push(head, "racer-cache", &object.cache.0);
    push(
        head,
        "racer-key",
        racer_wire::codec::encode_hex(&object.key.0),
    );
    Ok(())
}
fn version_fields(head: &mut MessageHead, version: &ObjectVersion) -> Result<()> {
    object_fields(head, &version.object)?;
    push(head, "racer-etag", version.etag.as_str());
    Ok(())
}
pub fn route_headers(
    clock: &racer_io::Clock,
    head: &mut MessageHead,
    route: &RouteBudget,
) -> Result<()> {
    if route.membership.0 == 0 {
        return Err(Error::InvalidRequest);
    }
    push(head, "racer-route-membership", route.membership.0);
    push_binary(head, "racer-route-request", &route.request.0);
    push_binary(head, "racer-route-attempt", &route.attempt.0);
    uuid(&route.destination.0)?;
    push(head, "racer-route-destination", &route.destination.0);
    push(head, "racer-route-attempts", route.remaining_attempts);
    push(
        head,
        "racer-route-deadline",
        encode_deadline(clock, route.deadline)?,
    );
    Ok(())
}
/// Encode every logical request field, including absent/present opaque context.
/// Authentication headers are added only by `Signatures`.
pub fn request_head(clock: &racer_io::Clock, request: &PeerRequest) -> Result<MessageHead> {
    if request
        .origin
        .metadata
        .as_ref()
        .map(|m| m.as_header())
        .is_some_and(|b| b.len() > 8192)
        || request
            .origin
            .authorization
            .as_ref()
            .is_some_and(|a| a.ciphertext.len() > 8192 + 16)
    {
        return Err(Error::InvalidRequest);
    }
    if request.origin.request != request.route.request
        || request.origin.attempt != request.route.attempt
    {
        return Err(Error::InvalidRequest);
    }
    let mut head = MessageHead {
        start: StartLine::Request {
            method: "POST".into(),
            target: "/racer/peer/v1".into(),
        },
        headers: Vec::new(),
    };
    push(&mut head, "racer-kind", "request");
    push(&mut head, "content-length", 0);
    let (op_object, mode) = match &request.operation {
        Operation::Page { page, mode } => {
            push(&mut head, "racer-operation", "page");
            version_fields(&mut head, &page.version)?;
            push(&mut head, "racer-page", page.number.0);
            // Informational only: no decoder reads it, the provider cuts the
            // page at the published page size. It spans the largest page so
            // request heads keep their size whatever the cluster page size.
            let start = page
                .number
                .0
                .checked_mul(PAGE_BYTES)
                .ok_or(Error::InvalidRange)?;
            let end = start
                .checked_add(PAGE_BYTES - 1)
                .ok_or(Error::InvalidRange)?;
            push(&mut head, "range", format!("bytes={start}-{end}"));
            (&page.version.object, mode)
        }
        Operation::Metadata {
            object: id,
            selector,
            mode,
        } => {
            object_fields(&mut head, id)?;
            push(&mut head, "racer-operation", "metadata");
            match selector {
                crate::model::MetadataSelector::Fresh => push(&mut head, "racer-selector", "fresh"),
                crate::model::MetadataSelector::Pinned(etag) => {
                    push(&mut head, "racer-selector", "pinned");
                    push(&mut head, "racer-etag", etag.as_str());
                }
            }
            (id, mode)
        }
        Operation::Prefetch { version, action } => {
            push(&mut head, "racer-operation", "prefetch");
            version_fields(&mut head, version)?;
            push(&mut head, "racer-prefetch-action", action.name());
            let pages =
                racer_core::prefetch::encode_pages(action.pages()).ok_or(Error::InvalidRequest)?;
            push_binary(&mut head, "racer-prefetch-pages", &pages);
            match action {
                PrefetchAction::Fill {
                    pages,
                    length,
                    content_type,
                    priority,
                    page_size,
                } => {
                    if !prefetch_fill_in_range(pages, *length, *page_size) {
                        return Err(Error::InvalidRequest);
                    }
                    push(&mut head, "racer-object-length", *length);
                    push(&mut head, "racer-page-size", page_size.get());
                    if let Some(content_type) = content_type {
                        push(&mut head, "racer-content-type", content_type.as_str());
                    }
                    push(&mut head, "racer-priority", priority.as_str());
                }
                PrefetchAction::Probe { .. } => {}
                PrefetchAction::PinFill {
                    prefill,
                    pages,
                    length,
                    content_type,
                    priority,
                    page_size,
                } => {
                    uuid(&prefill.0)?;
                    if !prefetch_fill_in_range(pages, *length, *page_size) {
                        return Err(Error::InvalidRequest);
                    }
                    push(&mut head, "racer-prefill-id", &prefill.0);
                    push(&mut head, "racer-object-length", *length);
                    push(&mut head, "racer-page-size", page_size.get());
                    if let Some(content_type) = content_type {
                        push(&mut head, "racer-content-type", content_type.as_str());
                    }
                    push(&mut head, "racer-priority", priority.as_str());
                }
                PrefetchAction::PinProbe { prefill, .. } => {
                    uuid(&prefill.0)?;
                    push(&mut head, "racer-prefill-id", &prefill.0);
                }
            }
            (&version.object, &PREFETCH_MODE)
        }
    };
    if op_object != &request.origin.object {
        return Err(Error::InvalidRequest);
    }
    if !matches!(mode, FetchMode::Acquire) && request.route.remaining_attempts != 0 {
        return Err(Error::InvalidRequest);
    }
    if matches!(mode, FetchMode::Ping)
        && (!matches!(request.operation, Operation::Page { .. })
            || request.origin.authorization.is_some()
            || request.origin.metadata.is_some())
    {
        return Err(Error::InvalidRequest);
    }
    push(
        &mut head,
        "racer-mode",
        match mode {
            FetchMode::CopyOnly => "copy",
            FetchMode::Acquire => "acquire",
            FetchMode::Ping => "ping",
        },
    );
    push_binary(&mut head, "racer-request", &request.origin.request.0);
    push_binary(&mut head, "racer-attempt", &request.origin.attempt.0);
    push(
        &mut head,
        "racer-metadata-present",
        u8::from(request.origin.metadata.is_some()),
    );
    if let Some(metadata) = &request.origin.metadata {
        push_binary(&mut head, "racer-metadata", metadata.as_header());
    }
    push(
        &mut head,
        "racer-authorization-present",
        u8::from(request.origin.authorization.is_some()),
    );
    if let Some(auth) = &request.origin.authorization {
        if auth.ciphertext.len() < 16 {
            return Err(Error::InvalidRequest);
        }
        push_binary(&mut head, "racer-authorization-key", &auth.key_id.0);
        push_binary(&mut head, "racer-authorization-nonce", &auth.nonce.0);
        push_binary(&mut head, "racer-authorization", &auth.ciphertext);
    }
    route_headers(clock, &mut head, &request.route)?;
    Ok(head)
}
/// Prefetch operations carry origin credentials for the owner's fill.
const PREFETCH_MODE: FetchMode = FetchMode::Acquire;

fn prefetch_action(head: &MessageHead) -> Result<PrefetchAction> {
    let pages = racer_core::prefetch::decode_pages(&bytes(head, "racer-prefetch-pages")?)
        .ok_or(Error::InvalidRequest)?;
    Ok(match field(head, "racer-prefetch-action")?.as_str() {
        "fill" => {
            let length = number(head, "racer-object-length")?;
            let page_size =
                racer_wire::object::PageSize::from_wire(number(head, "racer-page-size")?)
                    .map_err(|_| Error::InvalidRequest)?;
            if !prefetch_fill_in_range(&pages, length, page_size) {
                return Err(Error::InvalidRequest);
            }
            PrefetchAction::Fill {
                pages,
                length,
                page_size,
                content_type: head
                    .unique("racer-content-type")?
                    .map(crate::model::ContentType::parse)
                    .transpose()?,
                priority: racer_core::prefetch::Priority::parse(&field(head, "racer-priority")?)
                    .ok_or(Error::InvalidRequest)?,
            }
        }
        "probe" => PrefetchAction::Probe { pages },
        "pin-fill" => {
            let prefill_id = field(head, "racer-prefill-id")?;
            uuid(&prefill_id)?;
            let length = number(head, "racer-object-length")?;
            let page_size =
                racer_wire::object::PageSize::from_wire(number(head, "racer-page-size")?)
                    .map_err(|_| Error::InvalidRequest)?;
            if !prefetch_fill_in_range(&pages, length, page_size) {
                return Err(Error::InvalidRequest);
            }
            PrefetchAction::PinFill {
                prefill: racer_wire::control::PrefillId(prefill_id),
                pages,
                length,
                page_size,
                content_type: head
                    .unique("racer-content-type")?
                    .map(crate::model::ContentType::parse)
                    .transpose()?,
                priority: racer_core::prefetch::Priority::parse(&field(head, "racer-priority")?)
                    .ok_or(Error::InvalidRequest)?,
            }
        }
        "pin-probe" => {
            let prefill_id = field(head, "racer-prefill-id")?;
            uuid(&prefill_id)?;
            PrefetchAction::PinProbe {
                prefill: racer_wire::control::PrefillId(prefill_id),
                pages,
            }
        }
        _ => return Err(Error::InvalidRequest),
    })
}

fn metadata_fields(head: &mut MessageHead, metadata: &ObjectMetadata) -> Result<()> {
    version_fields(head, &metadata.version)?;
    push(head, "racer-length", metadata.length);
    push(head, "racer-expires", metadata.expires_at.to_header()?);
    push(head, "racer-metadata-version", 1);
    if let Some(content_type) = &metadata.content_type {
        push(head, "racer-content-type", content_type.as_str());
    }
    Ok(())
}
/// Encode all response outcomes against SHA-256 of the exact original authenticated
/// request. `path` is the verified forward path including the responder.
pub fn response_head(
    response: &PeerResponse,
    request_digest: &[u8; 32],
    path: &[NodeId],
) -> Result<MessageHead> {
    let mut head = response_prefix(request_digest, path)?;
    let (outcome, length) = match response {
        PeerResponse::Page {
            metadata: m,
            ciphertext,
        } => {
            ciphertext_fields(&mut head, m, ciphertext)?;
            ("page", u64::from(ciphertext.envelope().ciphertext_length))
        }
        PeerResponse::Metadata(m) => {
            metadata_fields(&mut head, m)?;
            ("metadata", 0)
        }
        PeerResponse::Miss => ("miss", 0),
        PeerResponse::NotFound => ("not-found", 0),
        PeerResponse::VersionUnavailable => ("version-unavailable", 0),
        PeerResponse::Unavailable => ("unavailable", 0),
        PeerResponse::Overloaded => ("overloaded", 0),
        PeerResponse::FlightFull => ("flight-full", 0),
        PeerResponse::OriginRejected => ("origin-rejected", 0),
        PeerResponse::OriginForbidden => ("origin-forbidden", 0),
        PeerResponse::StaleMembership => ("stale-membership", 0),
        PeerResponse::Prefetch(results) => {
            if results.is_empty() || results.len() > racer_core::prefetch::MAX_OPERATION_PAGES {
                return Err(Error::InvalidRequest);
            }
            push_binary(
                &mut head,
                "racer-prefetch-results",
                &racer_core::prefetch::encode_results(results),
            );
            ("prefetch", 0)
        }
    };
    head.start = StartLine::Response {
        status: match response {
            PeerResponse::NotFound => 404,
            PeerResponse::OriginRejected => 401,
            PeerResponse::OriginForbidden => 403,
            _ => 200,
        },
    };
    response_tail(&mut head, outcome, length);
    Ok(head)
}

/// A test-only page response head, matching [`response_head`] for
/// [`PeerResponse::Page`].
#[cfg(test)]
pub(crate) fn landed_response_head(
    metadata: &ObjectMetadata,
    envelope: &crate::model::PageEnvelope,
    request_digest: &[u8; 32],
    path: &[NodeId],
) -> Result<MessageHead> {
    let mut head = response_prefix(request_digest, path)?;
    page_fields(&mut head, metadata, envelope)?;
    response_tail(&mut head, "page", u64::from(envelope.ciphertext_length));
    Ok(head)
}

/// Start a canonical response with its retained request binding and reverse path.
fn response_prefix(binding: &[u8; 32], path: &[NodeId]) -> Result<MessageHead> {
    let mut head = MessageHead {
        start: StartLine::Response { status: 200 },
        headers: Vec::new(),
    };
    push(&mut head, "racer-kind", "response");
    push_binary(&mut head, "racer-request-binding", binding);
    push(&mut head, "racer-response-path", nodes(path)?);
    Ok(head)
}

/// Append the outcome and body framing in canonical order.
fn response_tail(head: &mut MessageHead, outcome: &str, length: u64) {
    push(head, "racer-outcome", outcome);
    push(head, "content-length", length);
}

/// Validate materialized body length before encoding its page descriptor.
fn ciphertext_fields(
    head: &mut MessageHead,
    metadata: &ObjectMetadata,
    ciphertext: &CiphertextPage,
) -> Result<()> {
    let envelope = ciphertext.envelope();
    if ciphertext.bytes().len() != envelope.ciphertext_length as usize {
        return Err(Error::InvalidRequest);
    }
    page_fields(head, metadata, envelope)
}

fn page_fields(
    head: &mut MessageHead,
    m: &ObjectMetadata,
    e: &crate::model::PageEnvelope,
) -> Result<()> {
    m.immutable().validate_page(e)?;
    if e.plaintext_length.checked_add(16) != Some(e.ciphertext_length) {
        return Err(Error::InvalidRequest);
    }
    metadata_fields(head, m)?;
    push(head, "racer-page", e.page.number.0);
    push_binary(head, "racer-page-key", &e.key_id.0);
    push(head, "racer-page-cipher", e.cipher as u32);
    push(head, "racer-page-size", e.page_size.get());
    push_binary(head, "racer-page-nonce", &e.nonce.0);
    push(head, "racer-plaintext-length", e.plaintext_length);
    push(head, "racer-ciphertext-length", e.ciphertext_length);
    let start = e
        .page
        .number
        .0
        .checked_mul(e.page_size.get())
        .ok_or(Error::InvalidRange)?;
    let end = start
        .checked_add(u64::from(e.plaintext_length))
        .and_then(|n| n.checked_sub(1))
        .ok_or(Error::InvalidRange)?;
    push(
        head,
        "content-range",
        format!("bytes {start}-{end}/{}", m.length),
    );
    Ok(())
}

/// The session of a connection that delivered a head, which attributes its proofs.
/// Every production peer exchange runs on a session; a missing one is a fault.
pub(crate) fn carrier(connection: &crate::http::ConnectionLease) -> Result<&Session> {
    connection
        .state()
        .session
        .as_ref()
        .ok_or(Error::Unauthorized)
}

/// Decode the canonical security profile while retaining charged body ownership.
pub struct SecurityCodec {
    admission: Rc<flow_control::Quotas<AdmissionPolicy>>,
    buffers: BufferPool,
}
impl SecurityCodec {
    pub fn new(admission: Rc<flow_control::Quotas<AdmissionPolicy>>, buffers: BufferPool) -> Self {
        Self { admission, buffers }
    }
    /// The receiving worker's allocation front end.
    pub(crate) fn buffers(&self) -> &BufferPool {
        &self.buffers
    }
}

/// A received response body and the admission that charged its staging.
pub(crate) enum ResponseBody {
    /// No body.
    Empty,
    /// Aligned staging from the receiving worker's pool, already charged.
    /// An unkeyed charge is swapped for one keyed to the page's cache.
    Aligned(crate::memory::CiphertextBuffer),
}
impl ResponseBody {
    fn len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::Aligned(buffer) => buffer.len(),
        }
    }
}
fn bytes(head: &MessageHead, name: &str) -> Result<Vec<u8>> {
    Ok(decode_binary(field(head, name)?.as_bytes())?)
}
fn array<const N: usize>(head: &MessageHead, name: &str) -> Result<[u8; N]> {
    bytes(head, name)?
        .try_into()
        .map_err(|_| Error::InvalidRequest)
}
fn object(head: &MessageHead) -> Result<ObjectId> {
    let cache = field(head, "racer-cache")?;
    uuid(&cache)?;
    if cache.is_empty() || cache.len() > 256 {
        return Err(Error::InvalidRequest);
    }
    let key = field(head, "racer-key")?;
    let decoded =
        racer_wire::codec::decode_hex(key.as_bytes()).map_err(|_| Error::InvalidRequest)?;
    Ok(ObjectId {
        cache: CacheId(cache),
        key: CacheKey(decoded),
    })
}
fn etag(head: &MessageHead) -> Result<StrongEtag> {
    StrongEtag::parse(field(head, "racer-etag")?.as_bytes()).map_err(Into::into)
}
fn version(head: &MessageHead) -> Result<ObjectVersion> {
    Ok(ObjectVersion {
        object: object(head)?,
        etag: etag(head)?,
    })
}
fn metadata(head: &MessageHead) -> Result<ObjectMetadata> {
    let content_type = match head.unique("racer-metadata-version")? {
        Some(b"1") => head
            .unique("racer-content-type")?
            .map(crate::model::ContentType::parse)
            .transpose()?,
        _ => return Err(Error::InvalidRequest),
    };
    Ok(ObjectMetadata {
        content_type,
        version: version(head)?,
        length: number(head, "racer-length")?,
        expires_at: ExpiresAt::from_unix_millis(number(head, "racer-expires")?)?,
    })
}

pub(crate) fn page_descriptor(head: &MessageHead) -> Result<(ObjectMetadata, PageEnvelope)> {
    let metadata = metadata(head)?;
    let envelope = PageEnvelope {
        cipher: crate::model::PageCipher::try_from(
            u32::try_from(number(head, "racer-page-cipher")?).map_err(|_| Error::InvalidRequest)?,
        )
        .map_err(|_| Error::InvalidRequest)?,
        page_size: racer_wire::object::PageSize::from_wire(number(head, "racer-page-size")?)
            .map_err(|_| Error::InvalidRequest)?,
        page: PageId {
            version: metadata.version.clone(),
            number: PageNumber(number(head, "racer-page")?),
        },
        key_id: KeyId(array(head, "racer-page-key")?),
        nonce: Nonce(array(head, "racer-page-nonce")?),
        plaintext_length: number(head, "racer-plaintext-length")?
            .try_into()
            .map_err(|_| Error::InvalidRequest)?,
        ciphertext_length: number(head, "racer-ciphertext-length")?
            .try_into()
            .map_err(|_| Error::InvalidRequest)?,
    };
    metadata.immutable().validate_page(&envelope)?;
    if envelope.plaintext_length.checked_add(16) != Some(envelope.ciphertext_length) {
        return Err(Error::InvalidRequest);
    }
    Ok((metadata, envelope))
}
fn present(head: &MessageHead, name: &str) -> Result<bool> {
    match number(head, name)? {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(Error::InvalidRequest),
    }
}

fn bodyless_response(head: &MessageHead, outcome: &str) -> Result<PeerResponse> {
    Ok(match outcome {
        "metadata" => PeerResponse::Metadata(metadata(head)?),
        "miss" => PeerResponse::Miss,
        "not-found" => PeerResponse::NotFound,
        "version-unavailable" => PeerResponse::VersionUnavailable,
        "unavailable" => PeerResponse::Unavailable,
        "overloaded" => PeerResponse::Overloaded,
        "flight-full" => PeerResponse::FlightFull,
        "origin-rejected" => PeerResponse::OriginRejected,
        "origin-forbidden" => PeerResponse::OriginForbidden,
        "stale-membership" => PeerResponse::StaleMembership,
        "prefetch" => PeerResponse::Prefetch(
            racer_core::prefetch::decode_results(&bytes(head, "racer-prefetch-results")?)
                .filter(|results| results.len() <= racer_core::prefetch::MAX_OPERATION_PAGES)
                .ok_or(Error::InvalidRequest)?,
        ),
        _ => return Err(Error::InvalidRequest),
    })
}
fn route(clock: &racer_io::Clock, head: &MessageHead) -> Result<RouteBudget> {
    Ok(RouteBudget {
        membership: MembershipVersion(number(head, "racer-route-membership")?),
        request: RequestId(array(head, "racer-route-request")?),
        attempt: AttemptId(array(head, "racer-route-attempt")?),
        destination: node_field(head, "racer-route-destination")?,
        remaining_attempts: number(head, "racer-route-attempts")?
            .try_into()
            .map_err(|_| Error::InvalidRequest)?,
        deadline: Deadline(peer_wire::decode_deadline(
            clock,
            number(head, "racer-route-deadline")?,
        )?),
    })
}
impl SecurityCodec {
    pub fn request(
        &self,
        authentication: ForwardedHead,
        scope: &RequestScope,
    ) -> Result<AuthenticatedRequest> {
        scope.check()?;
        let head = &authentication.original.head;
        // Reserve the complete encoded context before allocating decoded fields.
        let length = head.headers.iter().try_fold(0usize, |n, h| {
            n.checked_add(h.value.len()).ok_or(Error::InvalidRequest)
        })?;
        if length > MAX_HEAD {
            return Err(Error::InvalidRequest);
        }
        let _decode_reservation =
            self.admission
                .reserve(None, ResourceClass::RequestContext, length.max(1))?;
        let mode = match field(head, "racer-mode")?.as_str() {
            "copy" => FetchMode::CopyOnly,
            "acquire" => FetchMode::Acquire,
            "ping" => FetchMode::Ping,
            _ => return Err(Error::InvalidRequest),
        };
        let object = object(head)?;
        let reservation = self.admission.reserve(
            Some(&object.cache),
            ResourceClass::RequestContext,
            length.checked_add(512).ok_or(Error::InvalidRequest)?,
        )?;
        let operation = match field(head, "racer-operation")?.as_str() {
            "page" => Operation::Page {
                page: PageId {
                    version: version(head)?,
                    number: PageNumber(number(head, "racer-page")?),
                },
                mode,
            },
            "metadata" => Operation::Metadata {
                object: object.clone(),
                selector: match field(head, "racer-selector")?.as_str() {
                    "fresh" => MetadataSelector::Fresh,
                    "pinned" => MetadataSelector::Pinned(etag(head)?),
                    _ => return Err(Error::InvalidRequest),
                },
                mode,
            },
            "prefetch" => {
                if !matches!(mode, FetchMode::Acquire) {
                    return Err(Error::InvalidRequest);
                }
                Operation::Prefetch {
                    version: version(head)?,
                    action: prefetch_action(head)?,
                }
            }
            _ => return Err(Error::InvalidRequest),
        };
        let clock = scope.clock();
        let route = route(clock, head)?;
        let mut origin_scope = scope.clone();
        origin_scope.request = route.request;
        origin_scope.deadline.0 = origin_scope.deadline.0.min(route.deadline.0);
        let origin = PeerOriginContext {
            object,
            request: RequestId(array(head, "racer-request")?),
            attempt: AttemptId(array(head, "racer-attempt")?),
            metadata: if present(head, "racer-metadata-present")? {
                Some(OpaqueMetadata::from_header(&bytes(
                    head,
                    "racer-metadata",
                )?)?)
            } else {
                None
            },
            authorization: if present(head, "racer-authorization-present")? {
                Some(EncryptedAuthorization {
                    key_id: KeyId(array(head, "racer-authorization-key")?),
                    nonce: Nonce(array(head, "racer-authorization-nonce")?),
                    ciphertext: bytes(head, "racer-authorization")?,
                })
            } else {
                None
            },
            reservation,
            scope: origin_scope,
        };
        let request = PeerRequest {
            operation,
            origin,
            route,
        };
        peer_wire::agrees(head, &request_head(clock, &request)?, false)?;
        Ok(AuthenticatedRequest {
            authentication,
            request,
        })
    }
    pub fn response(
        &self,
        authentication: ForwardedHead,
        body: Vec<u8>,
        scope: &RequestScope,
    ) -> Result<AuthenticatedResponse> {
        let body = if body.is_empty() {
            ResponseBody::Empty
        } else {
            // Unkeyed staging; the decoder recharges it to the page's cache.
            let reservation = self.admission.reserve(
                None,
                ResourceClass::Ciphertext,
                self.buffers.aligned_capacity(body.len())?,
            )?;
            let mut buffer = self.buffers.aligned_ciphertext(reservation, body.len())?;
            buffer.as_mut_slice().copy_from_slice(&body);
            ResponseBody::Aligned(buffer)
        };
        self.response_body(authentication, body, scope)
    }
    /// Decode `body` staged under a caller's keyed Ciphertext `reservation`.
    #[cfg(test)]
    pub(crate) fn response_reserved(
        &self,
        authentication: ForwardedHead,
        body: Vec<u8>,
        reservation: flow_control::Charge<AdmissionPolicy>,
        scope: &RequestScope,
    ) -> Result<AuthenticatedResponse> {
        let mut buffer = self.buffers.encryption_output(reservation, body.len())?;
        buffer.as_mut_slice().copy_from_slice(&body);
        self.response_body(authentication, ResponseBody::Aligned(buffer), scope)
    }
    /// Decode a response, keeping an aligned body in place as the page.
    pub(crate) fn response_body(
        &self,
        authentication: ForwardedHead,
        body: ResponseBody,
        scope: &RequestScope,
    ) -> Result<AuthenticatedResponse> {
        scope.check()?;
        let head = &authentication.original.head;
        let outcome = field(head, "racer-outcome")?;
        let response = match outcome.as_str() {
            "page" => {
                let (metadata, envelope) = page_descriptor(head)?;
                if body.len() != envelope.ciphertext_length as usize {
                    return Err(Error::InvalidRequest);
                }
                let ciphertext = match body {
                    ResponseBody::Empty => return Err(Error::InvalidRequest),
                    ResponseBody::Aligned(mut buffer) => {
                        if buffer.charge().key().is_none() && self.admission.owns(buffer.charge()) {
                            let keyed = self.admission.reserve(
                                Some(&metadata.version.object.cache),
                                ResourceClass::Ciphertext,
                                buffer.capacity(),
                            )?;
                            // The unkeyed staging charge is released here.
                            drop(
                                buffer
                                    .replace_charge(keyed)
                                    .map_err(|_| Error::InvalidConfiguration)?,
                            );
                        }
                        let reservation = buffer.charge();
                        reservation.validate(ResourceClass::Ciphertext, buffer.capacity())?;
                        if !self.admission.owns(reservation)
                            || reservation.key() != Some(&metadata.version.object.cache)
                        {
                            return Err(Error::InvalidRequest);
                        }
                        self.buffers.aligned_ciphertext_page(buffer, envelope)?
                    }
                };
                PeerResponse::Page {
                    metadata,
                    ciphertext,
                }
            }
            outcome => {
                if body.len() != 0 {
                    return Err(Error::InvalidRequest);
                }
                bodyless_response(head, outcome)?
            }
        };
        let binding = array(head, "racer-request-binding")?;
        let path = decode_nodes(field(head, "racer-response-path")?.as_bytes())?;
        peer_wire::agrees(head, &response_head(&response, &binding, &path)?, false)?;
        Ok(AuthenticatedResponse {
            authentication,
            response,
        })
    }
}
#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn page_cipher_header_is_required_canonical_and_known() {
        let version = ObjectVersion {
            object: ObjectId {
                cache: CacheId("00000000-0000-4000-8000-000000000001".into()),
                key: CacheKey([0; 32]),
            },
            etag: StrongEtag::test_value("v1"),
        };
        let metadata = ObjectMetadata {
            version: version.clone(),
            content_type: None,
            length: 1,
            expires_at: ExpiresAt::from_system_time(UNIX_EPOCH).unwrap(),
        };
        let envelope = PageEnvelope {
            page_size: racer_wire::object::PageSize::DEFAULT,
            cipher: crate::model::PageCipher::Xaes256Gcm,
            page: PageId {
                version,
                number: PageNumber(0),
            },
            key_id: KeyId([0; 16]),
            nonce: Nonce([0; 24]),
            plaintext_length: 1,
            ciphertext_length: 17,
        };
        let head = landed_response_head(&metadata, &envelope, &[0; 32], &[]).unwrap();
        assert_eq!(page_descriptor(&head).unwrap().1, envelope);
        for value in [
            None,
            Some("0"),
            Some("2"),
            Some("01"),
            Some("4294967296"),
            Some("invalid"),
        ] {
            let mut changed = landed_response_head(&metadata, &envelope, &[0; 32], &[]).unwrap();
            changed.headers.retain(|h| h.name != "racer-page-cipher");
            if let Some(value) = value {
                push(&mut changed, "racer-page-cipher", value);
            }
            assert!(page_descriptor(&changed).is_err(), "{value:?}");
        }
        let mut duplicate = head;
        push(&mut duplicate, "racer-page-cipher", 1);
        assert!(page_descriptor(&duplicate).is_err());
    }

    /// Keep ordered wire fields independent of the production response builders.
    #[test]
    fn page_response_headers_preserve_exact_fields_and_order() {
        let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
            crate::test_support::cluster::config(false).limits,
        )));
        let metadata = ObjectMetadata {
            content_type: None,
            version: ObjectVersion {
                object: ObjectId {
                    cache: CacheId("00000000-0000-4000-8000-000000000001".into()),
                    key: CacheKey([0; 32]),
                },
                etag: StrongEtag::test_value("v1"),
            },
            length: 3,
            expires_at: ExpiresAt::from_system_time(UNIX_EPOCH).unwrap(),
        };
        let envelope = PageEnvelope {
            page_size: racer_wire::object::PageSize::DEFAULT,
            cipher: crate::model::PageCipher::Xaes256Gcm,
            page: PageId {
                version: metadata.version.clone(),
                number: PageNumber(0),
            },
            key_id: KeyId([0; 16]),
            nonce: Nonce([0; 24]),
            plaintext_length: 3,
            ciphertext_length: 19,
        };
        let page = BufferPool::new(admission.clone())
            .ciphertext(
                admission
                    .reserve(
                        Some(&metadata.version.object.cache),
                        ResourceClass::Ciphertext,
                        19,
                    )
                    .unwrap(),
                envelope.clone(),
                vec![9; 19],
            )
            .unwrap();
        let prefix = vec![
            ("racer-kind", "response"),
            (
                "racer-request-binding",
                "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
            ),
            ("racer-response-path", ""),
            ("racer-cache", "00000000-0000-4000-8000-000000000001"),
            (
                "racer-key",
                "0000000000000000000000000000000000000000000000000000000000000000",
            ),
            ("racer-etag", "\"v1\""),
            ("racer-length", "3"),
            ("racer-expires", "0"),
            ("racer-metadata-version", "1"),
        ];
        let page_fields = [
            ("racer-page", "0"),
            ("racer-page-key", "AAAAAAAAAAAAAAAAAAAAAA=="),
            ("racer-page-cipher", "1"),
            ("racer-page-size", "16777216"),
            ("racer-page-nonce", "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
            ("racer-plaintext-length", "3"),
            ("racer-ciphertext-length", "19"),
            ("content-range", "bytes 0-2/3"),
        ];
        {
            let mut expected = prefix.clone();
            let response = PeerResponse::Page {
                metadata: metadata.clone(),
                ciphertext: page.clone(),
            };
            expected.extend(page_fields);
            expected.push(("racer-outcome", "page"));
            expected.push(("content-length", "19"));
            let head = response_head(&response, &[0; 32], &[]).unwrap();
            assert!(matches!(head.start, StartLine::Response { status: 200 }));
            let fields = |head: &MessageHead| {
                head.headers
                    .iter()
                    .map(|h| (h.name.clone(), h.value.clone()))
                    .collect::<Vec<_>>()
            };
            let owned = |fields: Vec<(&str, &str)>| {
                fields
                    .into_iter()
                    .map(|(n, v)| (n.to_owned(), v.as_bytes().to_vec()))
                    .collect::<Vec<_>>()
            };
            assert_eq!(fields(&head), owned(expected));
        }
        assert_eq!(
            admission.used(ResourceClass::Ciphertext),
            page_alloc::buf::GRANULE
        );
        for (response, status, outcome) in [
            (PeerResponse::NotFound, 404, "not-found"),
            (PeerResponse::OriginRejected, 401, "origin-rejected"),
            (PeerResponse::OriginForbidden, 403, "origin-forbidden"),
            (PeerResponse::Overloaded, 200, "overloaded"),
            (PeerResponse::FlightFull, 200, "flight-full"),
        ] {
            let head = response_head(&response, &[0; 32], &[]).unwrap();
            assert!(
                matches!(head.start, StartLine::Response { status: actual } if actual == status)
            );
            assert_eq!(head.headers.len(), 5);
            assert_eq!(head.headers[3].value, outcome.as_bytes());
            assert_eq!(head.headers[4].value, b"0");
        }
        let mut invalid = envelope.clone();
        invalid.ciphertext_length = 18;
        assert!(landed_response_head(&metadata, &invalid, &[0; 32], &[]).is_err());
        invalid = envelope;
        invalid.page.version.etag = StrongEtag::test_value("other");
        assert!(landed_response_head(&metadata, &invalid, &[0; 32], &[]).is_err());
        let mut page = page;
        Arc::get_mut(&mut page.inner).unwrap().fixture_pop();
        assert!(matches!(
            response_head(
                &PeerResponse::Page {
                    metadata,
                    ciphertext: page,
                },
                &[0; 32],
                &[]
            ),
            Err(Error::InvalidRequest)
        ));
    }

    #[test]
    fn pin_fill_and_pin_probe_round_trip_and_validate_prefill_id() {
        let env = racer_io::Env::host();
        let clock = &env.ctx.clock;
        let signers = crate::peer::tests::signers(&env);
        let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
            crate::test_support::cluster::config(false).limits,
        )));
        let buffers = BufferPool::new(admission.clone());
        let codec = SecurityCodec::new(admission.clone(), buffers);
        let scope = RequestScope::on(
            clock,
            RequestId([9; 16]),
            clock.now() + Duration::from_secs(30),
        )
        .unwrap();

        let version = ObjectVersion {
            object: ObjectId {
                cache: CacheId("00000000-0000-4000-8000-000000000001".into()),
                key: CacheKey([7; 32]),
            },
            etag: StrongEtag::test_value("v1"),
        };
        let prefill = racer_wire::control::PrefillId("11111111-1111-4111-8111-111111111111".into());
        let build_req = |action: PrefetchAction, with_meta: bool, req_id: u8| PeerRequest {
            operation: Operation::Prefetch {
                version: version.clone(),
                action,
            },
            origin: PeerOriginContext {
                object: version.object.clone(),
                request: RequestId([req_id; 16]),
                attempt: AttemptId([req_id.wrapping_add(1); 16]),
                metadata: with_meta.then(|| {
                    crate::security::OpaqueMetadata::from_header(
                        b"{\"schema\":1,\"bucket\":\"models\",\"key\":\"llama/a.bin\"}",
                    )
                    .unwrap()
                }),
                authorization: None,
                reservation: admission
                    .reserve(None, ResourceClass::RequestContext, 1)
                    .unwrap(),
                scope: scope.clone(),
            },
            route: RouteBudget {
                membership: MembershipVersion(3),
                request: RequestId([req_id; 16]),
                attempt: AttemptId([req_id.wrapping_add(1); 16]),
                destination: signers[1].node().clone(),
                remaining_attempts: 3,
                deadline: Deadline(clock.now() + Duration::from_secs(20)),
            },
        };

        let fill_action = PrefetchAction::PinFill {
            prefill: prefill.clone(),
            pages: vec![0, 2, 5],
            length: 100_000_000,
            content_type: Some(
                crate::model::ContentType::parse(b"application/octet-stream").unwrap(),
            ),
            priority: racer_core::prefetch::Priority::Normal,
            page_size: racer_wire::object::PageSize::DEFAULT,
        };
        let mut head = request_head(clock, &build_req(fill_action.clone(), true, 1)).unwrap();
        push(&mut head, "racer-receiver", &signers[1].node().0);
        let decoded = codec
            .request(
                ForwardedHead {
                    original: Arc::new(signers[0].authenticate(head).unwrap()),
                },
                &scope,
            )
            .unwrap();
        let Operation::Prefetch {
            version: decoded_ver,
            action: decoded_action,
        } = decoded.request.operation
        else {
            panic!("expected Operation::Prefetch");
        };
        assert_eq!(decoded_ver, version);
        assert_eq!(decoded_action, fill_action);
        assert_eq!(
            decoded
                .request
                .origin
                .metadata
                .as_ref()
                .unwrap()
                .as_header(),
            b"{\"schema\":1,\"bucket\":\"models\",\"key\":\"llama/a.bin\"}"
        );

        let probe_action = PrefetchAction::PinProbe {
            prefill,
            pages: vec![0, 2],
        };
        let mut probe_head =
            request_head(clock, &build_req(probe_action.clone(), false, 3)).unwrap();
        push(&mut probe_head, "racer-receiver", &signers[1].node().0);
        let decoded_probe = codec
            .request(
                ForwardedHead {
                    original: Arc::new(signers[0].authenticate(probe_head).unwrap()),
                },
                &scope,
            )
            .unwrap();
        let Operation::Prefetch {
            version: decoded_probe_ver,
            action: decoded_probe_action,
        } = decoded_probe.request.operation
        else {
            panic!("expected Operation::Prefetch");
        };
        assert_eq!(decoded_probe_ver, version);
        assert_eq!(decoded_probe_action, probe_action);

        for bad in [
            None,
            Some("not-a-uuid"),
            Some("11111111-1111-4111-8111-11111111111G"),
        ] {
            let mut mutated =
                request_head(clock, &build_req(fill_action.clone(), true, 5)).unwrap();
            mutated.headers.retain(|h| h.name != "racer-prefill-id");
            if let Some(value) = bad {
                push(&mut mutated, "racer-prefill-id", value);
            }
            push(&mut mutated, "racer-receiver", &signers[1].node().0);
            let auth = ForwardedHead {
                original: Arc::new(signers[0].authenticate(mutated).unwrap()),
            };
            assert!(
                codec.request(auth, &scope).is_err(),
                "accepted bad prefill id: {bad:?}"
            );
        }

        let outcomes = vec![
            racer_core::prefetch::PageResult::Admitted,
            racer_core::prefetch::PageResult::Resident,
            racer_core::prefetch::PageResult::Failed(
                racer_core::prefetch::FailCode::InsufficientCapacity,
            ),
        ];
        let mut resp_head =
            response_head(&PeerResponse::Prefetch(outcomes.clone()), &[0; 32], &[]).unwrap();
        push(&mut resp_head, "racer-receiver", &signers[0].node().0);
        let decoded_resp = codec
            .response(
                ForwardedHead {
                    original: Arc::new(signers[1].authenticate(resp_head).unwrap()),
                },
                Vec::new(),
                &scope,
            )
            .unwrap();
        let PeerResponse::Prefetch(actual) = decoded_resp.response else {
            panic!("expected prefetch response");
        };
        assert_eq!(actual, outcomes);
    }

    mod metadata_tests {
        use super::*;
        #[test]
        fn received_page_keeps_one_charge_and_rejects_foreign_reservations() {
            let env = racer_io::Env::host();
            let signers = crate::peer::tests::signers(&env);
            let cache = CacheId("cccccccc-1111-4111-8111-111111111111".into());
            let mut limits = crate::test_support::cluster::config(false).limits;
            // One pooled page: a second charge would exceed the limit.
            limits.ciphertext_bytes =
                std::num::NonZeroUsize::new(page_alloc::buf::GRANULE).unwrap();
            let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
                limits.clone(),
            )));
            let foreign = flow_control::Quotas::new(AdmissionPolicy::new(limits));
            let buffers = BufferPool::new(admission.clone());
            let codec = SecurityCodec::new(admission.clone(), buffers.clone());
            let metadata = ObjectMetadata {
                content_type: None,
                version: ObjectVersion {
                    object: ObjectId {
                        cache: cache.clone(),
                        key: CacheKey([3; 32]),
                    },
                    etag: StrongEtag::test_value("v1"),
                },
                length: 3,
                expires_at: ExpiresAt::from_system_time(UNIX_EPOCH).unwrap(),
            };
            let page = buffers
                .ciphertext(
                    admission
                        .reserve(Some(&cache), ResourceClass::Ciphertext, 19)
                        .unwrap(),
                    PageEnvelope {
                        page_size: racer_wire::object::PageSize::DEFAULT,
                        cipher: crate::model::PageCipher::Xaes256Gcm,
                        page: PageId {
                            version: metadata.version.clone(),
                            number: PageNumber(0),
                        },
                        key_id: KeyId([1; 16]),
                        nonce: Nonce([2; 24]),
                        plaintext_length: 3,
                        ciphertext_length: 19,
                    },
                    vec![9; 19],
                )
                .unwrap();
            let response = PeerResponse::Page {
                metadata,
                ciphertext: page,
            };
            let mut head = response_head(
                &response,
                &[3; 32],
                &[signers[0].node().clone(), signers[2].node().clone()],
            )
            .unwrap();
            push(&mut head, "racer-receiver", &signers[0].node().0);
            let authentication = ForwardedHead {
                original: std::sync::Arc::new(signers[2].authenticate(head).unwrap()),
            };
            drop(response);
            let scope = RequestScope::host(
                RequestId([1; 16]),
                racer_io::Clock::host().now() + Duration::from_secs(30),
            )
            .unwrap();
            for case in 0..5 {
                let reservation = match case {
                    1 => foreign.reserve(Some(&cache), ResourceClass::Ciphertext, 19),
                    2 => admission.reserve(
                        Some(&CacheId("other".into())),
                        ResourceClass::Ciphertext,
                        19,
                    ),
                    3 => admission.reserve(Some(&cache), ResourceClass::Plaintext, 19),
                    4 => admission.reserve(Some(&cache), ResourceClass::Ciphertext, 18),
                    _ => admission.reserve(Some(&cache), ResourceClass::Ciphertext, 19),
                }
                .unwrap();
                let auth = ForwardedHead {
                    original: authentication.original.clone(),
                };
                let result = codec.response_reserved(auth, vec![9; 19], reservation, &scope);
                if case == 0 {
                    let result = result.unwrap();
                    assert_eq!(
                        admission.used(ResourceClass::Ciphertext),
                        page_alloc::buf::GRANULE
                    );
                    let PeerResponse::Page { ciphertext, .. } = result.response else {
                        panic!("page required")
                    };
                    assert_eq!(ciphertext.bytes(), &[9; 19]);
                    drop(ciphertext);
                } else {
                    assert!(
                        result.is_err(),
                        "foreign or insufficient charge accepted: {case}"
                    );
                }
                assert_eq!(admission.used(ResourceClass::Ciphertext), 0);
                assert_eq!(admission.used(ResourceClass::Plaintext), 0);
                assert_eq!(foreign.used(ResourceClass::Ciphertext), 0);
            }
        }
        #[test]
        fn received_aligned_body_becomes_disk_aligned_page_and_rejects_mismatches() {
            let env = racer_io::Env::host();
            let signers = crate::peer::tests::signers(&env);
            let cache = CacheId("cccccccc-1111-4111-8111-111111111111".into());
            let limits = crate::test_support::cluster::config(false).limits;
            let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
                limits.clone(),
            )));
            let foreign = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(limits)));
            let buffers = BufferPool::new(admission.clone());
            let foreign_buffers = BufferPool::new(foreign.clone());
            let codec = SecurityCodec::new(admission.clone(), buffers.clone());
            let metadata = ObjectMetadata {
                content_type: None,
                version: ObjectVersion {
                    object: ObjectId {
                        cache: cache.clone(),
                        key: CacheKey([3; 32]),
                    },
                    etag: StrongEtag::test_value("v1"),
                },
                length: 3,
                expires_at: ExpiresAt::from_system_time(UNIX_EPOCH).unwrap(),
            };
            let page = buffers
                .ciphertext(
                    admission
                        .reserve(Some(&cache), ResourceClass::Ciphertext, 19)
                        .unwrap(),
                    PageEnvelope {
                        page_size: racer_wire::object::PageSize::DEFAULT,
                        cipher: crate::model::PageCipher::Xaes256Gcm,
                        page: PageId {
                            version: metadata.version.clone(),
                            number: PageNumber(0),
                        },
                        key_id: KeyId([1; 16]),
                        nonce: Nonce([2; 24]),
                        plaintext_length: 3,
                        ciphertext_length: 19,
                    },
                    vec![9; 19],
                )
                .unwrap();
            let response = PeerResponse::Page {
                metadata,
                ciphertext: page,
            };
            let mut head = response_head(
                &response,
                &[3; 32],
                &[signers[0].node().clone(), signers[2].node().clone()],
            )
            .unwrap();
            push(&mut head, "racer-receiver", &signers[0].node().0);
            let original = std::sync::Arc::new(signers[2].authenticate(head).unwrap());
            drop(response);
            let scope = RequestScope::host(
                RequestId([1; 16]),
                racer_io::Clock::host().now() + Duration::from_secs(30),
            )
            .unwrap();
            let alignment = crate::memory::default_disk_alignment();
            let capacity = buffers.aligned_capacity(19).unwrap();
            for case in 0..4 {
                let (pool, quotas, key, length) = match case {
                    1 => (&foreign_buffers, &foreign, cache.clone(), 19),
                    2 => (&buffers, &admission, CacheId("other".into()), 19),
                    3 => (&buffers, &admission, cache.clone(), 18),
                    _ => (&buffers, &admission, cache.clone(), 19),
                };
                let mut body = pool
                    .aligned_ciphertext(
                        quotas
                            .reserve(Some(&key), ResourceClass::Ciphertext, capacity)
                            .unwrap(),
                        length,
                    )
                    .unwrap();
                body.as_mut_slice().fill(9);
                let auth = ForwardedHead {
                    original: original.clone(),
                };
                let result = codec.response_body(auth, ResponseBody::Aligned(body), &scope);
                if case == 0 {
                    let result = result.unwrap();
                    assert_eq!(admission.used(ResourceClass::Ciphertext), capacity);
                    let PeerResponse::Page { ciphertext, .. } = result.response else {
                        panic!("page required")
                    };
                    assert_eq!(ciphertext.bytes(), &[9; 19]);
                    let disk = ciphertext.disk_body(alignment).expect("aligned page");
                    assert_eq!(disk.len(), 4096);
                    assert!(disk[19..].iter().all(|byte| *byte == 0));
                    drop(ciphertext);
                } else {
                    assert!(
                        matches!(result, Err(Error::InvalidRequest)),
                        "mismatched aligned body accepted: {case}"
                    );
                }
                assert_eq!(admission.used(ResourceClass::Ciphertext), 0);
                assert_eq!(foreign.used(ResourceClass::Ciphertext), 0);
            }
        }
        #[test]
        fn explicit_metadata_version_round_trips_and_rejects_unknown_or_unsigned_shape() {
            let mut m = ObjectMetadata {
                content_type: None,
                version: ObjectVersion {
                    object: ObjectId {
                        cache: CacheId(crate::test_support::security::CACHE.into()),
                        key: CacheKey([0; 32]),
                    },
                    etag: StrongEtag::test_value("v1"),
                },
                length: 17,
                expires_at: ExpiresAt::from_system_time(UNIX_EPOCH).unwrap(),
            };
            let path = [NodeId(crate::test_support::security::NODE.into())];
            for typed in [false, true] {
                if typed {
                    m.content_type = Some(
                        crate::model::ContentType::parse(b"text/plain; charset=utf-8").unwrap(),
                    );
                }
                let head =
                    response_head(&PeerResponse::Metadata(m.clone()), &[0; 32], &path).unwrap();
                assert_eq!(metadata(&head).unwrap(), m);
                let mut missing_version =
                    response_head(&PeerResponse::Metadata(m.clone()), &[0; 32], &path).unwrap();
                missing_version
                    .headers
                    .retain(|h| h.name != "racer-metadata-version");
                assert!(metadata(&missing_version).is_err());
                assert_eq!(
                    head.unique("racer-metadata-version").unwrap(),
                    Some(b"1".as_slice())
                );
                assert_eq!(
                    head.unique("content-length").unwrap(),
                    Some(b"0".as_slice())
                );
                if typed {
                    for value in [b"2".as_slice(), b"0", b""] {
                        let mut bad =
                            response_head(&PeerResponse::Metadata(m.clone()), &[0; 32], &path)
                                .unwrap();
                        bad.headers
                            .iter_mut()
                            .find(|h| h.name == "racer-metadata-version")
                            .unwrap()
                            .value = value.to_vec();
                        assert!(metadata(&bad).is_err());
                    }
                    let mut bad =
                        response_head(&PeerResponse::Metadata(m.clone()), &[0; 32], &path).unwrap();
                    push(&mut bad, "racer-content-type", "text/plain");
                    assert!(metadata(&bad).is_err());
                }
            }
        }
    }

    mod envelope_tests {
        use super::*;
        fn envelope() -> ForwardedHead {
            ForwardedHead {
                original: Arc::new(AuthenticatedHead {
                    head: MessageHead {
                        start: StartLine::Response { status: 404 },
                        headers: vec![
                            Header {
                                name: "racer-opaque".into(),
                                value: b"AAEC/w==".to_vec(),
                            },
                            Header {
                                name: "racer-signer".into(),
                                value: crate::test_support::security::node(0).0.into_bytes(),
                            },
                        ],
                    },
                    peer: None,
                }),
            }
        }
        #[test]
        fn envelope_preserves_proof_and_opaque_headers() {
            let original = envelope();
            let (decoded, length) = decode_envelope(
                encode_envelope(&original, true, 27).unwrap(),
                true,
                &peer_wire::test_util::AnyPeer,
            )
            .unwrap();
            assert_eq!(length, 27);
            assert_eq!(
                peer_wire::proof_digest(&decoded.original).unwrap(),
                peer_wire::proof_digest(&original.original).unwrap()
            );
            assert_eq!(decoded.original.head.headers[0].value, b"AAEC/w==");
        }
        #[test]
        fn rejects_versions_duplicates_holes_and_request_bodies() {
            for version in ["0", "1", "2", "10"] {
                let mut head = encode_envelope(&envelope(), false, 0).unwrap();
                head.headers[0].value = version.as_bytes().to_vec();
                assert!(decode_envelope(head, false, &peer_wire::test_util::AnyPeer).is_err());
            }
            let mut head = encode_envelope(&envelope(), false, 0).unwrap();
            head.headers.push(Header {
                name: "Content-Length".into(),
                value: b"0".to_vec(),
            });
            assert!(decode_envelope(head, false, &peer_wire::test_util::AnyPeer).is_err());
            let mut head = encode_envelope(&envelope(), false, 0).unwrap();
            head.headers.push(Header {
                name: "racer-hop-1".into(),
                value: encode_proof(&envelope().original).unwrap(),
            });
            assert!(decode_envelope(head, false, &peer_wire::test_util::AnyPeer).is_err());
            assert!(encode_envelope(&envelope(), false, 1).is_err());
            assert!(encode_envelope(&envelope(), true, usize::MAX).is_err());
        }
        #[test]
        fn rejects_trailing_or_oversized_embedded_head() {
            let mut encoded = STANDARD
                .decode(encode_proof(&envelope().original).unwrap())
                .unwrap();
            encoded.extend_from_slice(b"extra");
            assert!(decode_proof(STANDARD.encode(encoded).as_bytes()).is_err());
            assert!(decode_proof(&vec![b'A'; MAX_PROOF_HEAD * 2]).is_err());
        }
        #[test]
        fn maximum_proof_heads_fit_the_outer_session_head() {
            let env = racer_io::Env::host();
            let signers = crate::test_support::security::network(&env, 2);
            let mut head = MessageHead {
                start: StartLine::Response { status: 200 },
                headers: vec![
                    Header {
                        name: "racer-receiver".into(),
                        value: signers[1].node().0.as_bytes().to_vec(),
                    },
                    Header {
                        name: "padding".into(),
                        value: b"x".to_vec(),
                    },
                ],
            };
            let small = signers[0].authenticate(head).unwrap();
            let codec = Codec::new(MAX_PROOF_HEAD);
            let length = codec.encode_head(&small.head).unwrap().len();
            head = small.head;
            head.headers
                .retain(|h| !is_auth_field(&h.name) || h.name == "racer-receiver");
            head.headers
                .iter_mut()
                .find(|h| h.name == "padding")
                .unwrap()
                .value
                .resize(1 + MAX_PROOF_HEAD - length, b'x');
            let maximum = signers[0].authenticate(head).unwrap();
            assert_eq!(
                codec.encode_head(&maximum.head).unwrap().len(),
                MAX_PROOF_HEAD
            );
            let encoded = encode_proof(&maximum).unwrap();
            assert!(encoded.len() > MAX_PROOF_HEAD);
            let envelope = ForwardedHead {
                original: Arc::new(maximum),
            };
            let mut outer = encode_envelope(&envelope, true, 0).unwrap();
            push(&mut outer, "racer-sequence", u64::MAX);
            push(&mut outer, "racer-mac", binary(&[0; 32]));
            assert!(Codec::new(MAX_ENVELOPE_HEAD).encode_head(&outer).is_ok());
            let mut too_large = decode_proof(&encoded).unwrap();
            too_large
                .head
                .headers
                .iter_mut()
                .find(|h| h.name == "padding")
                .unwrap()
                .value
                .push(b'x');
            assert!(matches!(
                encode_proof(&too_large),
                Err(peer_wire::Error::HeaderTooLarge)
            ));
            let mut decoded = STANDARD.decode(&encoded).unwrap();
            decoded.insert(decoded.len() - 4, b'x');
            assert!(decode_proof(STANDARD.encode(decoded).as_bytes()).is_err());
        }
    }

    pub(crate) mod sessions {
        use super::*;
        use crate::admission::AdmissionPolicy;
        use crate::admission::ResourceClass;
        use crate::http::Codec;
        use crate::http::Endpoint;
        use crate::model::RequestId;
        use crate::runtime::Reactor;
        use std::future::Future;
        use std::task::Context;
        use std::task::Poll;
        fn frame() -> MessageHead {
            MessageHead {
                start: StartLine::Request {
                    method: "POST".into(),
                    target: REQUEST_TARGET.into(),
                },
                headers: vec![http1::Header {
                    name: "content-length".into(),
                    value: b"0".to_vec(),
                }],
            }
        }
        fn clone_head(head: &MessageHead) -> MessageHead {
            let codec = Codec::new(MAX_ENVELOPE_HEAD);
            codec
                .decode_head(&codec.encode_head(head).unwrap())
                .unwrap()
                .unwrap()
                .0
        }
        pub(crate) fn pair(env: &racer_io::Env) -> (Session, Session) {
            let n = crate::test_support::security::network(env, 3);
            let id = random().unwrap();
            (
                peer_wire::test_util::session(n[0].clone(), &n[1], id, 0),
                peer_wire::test_util::session(n[1].clone(), &n[0], id, 1),
            )
        }
        pub(crate) fn signer(session: &Session) -> Rc<Signatures> {
            session.signatures.clone()
        }
        pub(crate) fn hello(signatures: &Signatures, peer: &NodeId) -> MessageHead {
            peer_wire::test_util::session_head(signatures, peer, "hello", &[1; 32], &[0; 32], false)
                .unwrap()
        }
        pub(crate) fn finish(
            signatures: &Signatures,
            peer: &NodeId,
            challenge: MessageHead,
        ) -> MessageHead {
            let (_, a, b) = peer_wire::test_util::verify_session(
                signatures,
                challenge,
                Some(peer),
                "challenge",
                true,
            )
            .unwrap();
            assert_eq!(a, [1; 32]);
            peer_wire::test_util::session_head(signatures, peer, "finish", &a, &b, false).unwrap()
        }
        fn drive<T>(reactor: &Reactor, future: impl Future<Output = T>) -> T {
            let mut future = std::pin::pin!(future);
            let mut cx = Context::from_waker(futures::task::noop_waker_ref());
            let watchdog = Instant::now() + Duration::from_secs(30);
            loop {
                if let Poll::Ready(value) = future.as_mut().poll(&mut cx) {
                    return value;
                }
                assert!(Instant::now() < watchdog);
                reactor.poll_budgeted(128).unwrap();
                reactor.wait(Duration::from_millis(1)).unwrap();
            }
        }
        #[test]
        fn historical_proof_requires_fresh_head_and_session_cannot_be_reinstalled() {
            let env = racer_io::Env::host();
            let (mut a, mut b) = pair(&env);
            let mut original = frame();
            push(&mut original, "racer-receiver", &a.peer.node().0);
            let proof = std::sync::Arc::new(a.signatures.authenticate(original).unwrap());
            let auth = ForwardedHead {
                original: proof.clone(),
            };
            let mut previous = None;
            for sequence in 1..=2 {
                let wire = a
                    .authenticate(encode_envelope(&auth, false, 0).unwrap())
                    .unwrap();
                let copy = clone_head(&wire);
                let decoded = b.admit(wire).unwrap();
                let (retained, _) =
                    decode_envelope(decoded, false, &peer_wire::test_util::AnyPeer).unwrap();
                assert_eq!(
                    peer_wire::proof_digest(&retained.original).unwrap(),
                    peer_wire::proof_digest(&proof).unwrap()
                );
                assert_eq!(b.rx, sequence);
                if let Some(old) = previous {
                    assert!(b.admit(old).is_err());
                }
                previous = Some(copy);
            }
            let admission = flow_control::Quotas::new(AdmissionPolicy::new(
                crate::test_support::cluster::config(false).limits,
            ));
            let (socket, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
            let mut conn = crate::http::from_accepted(socket.into(), &admission).unwrap();
            crate::http::install_session(&mut conn, a).unwrap();
            assert!(crate::http::install_session(&mut conn, b).is_err());
            conn.set_framing(Some(0), Some(0), false);
            conn.next_round().unwrap();
            assert!(!conn.is_reusable());
            assert_eq!(conn.state().session.as_ref().unwrap().tx, 2);
        }
        #[test]
        fn parallel_connections_isolate_counters_and_wall_rollback_cannot_resurrect_frames() {
            let clock =
                racer_io::SimClock::new_at(92, Instant::now(), std::time::SystemTime::now());
            let environment = clock.ctx(1);
            let env = racer_io::Env::new(racer_io::Driver::Uring, environment.clone());
            let (mut a, mut b) = pair(&env);
            let id = random().unwrap();
            let mut other_a =
                peer_wire::test_util::session(a.signatures.clone(), &b.signatures, id, 0);
            let mut other_b =
                peer_wire::test_util::session(b.signatures.clone(), &a.signatures, id, 1);
            let old = a.authenticate(frame()).unwrap();
            b.admit(clone_head(&old)).unwrap();
            assert!(other_b.admit(clone_head(&old)).is_err());
            assert_eq!(other_b.rx, 0);
            other_b
                .admit(other_a.authenticate(frame()).unwrap())
                .unwrap();
            clock.advance(Duration::from_secs(61));
            clock.set_wall_time(env.ctx.clock.wall_now() - Duration::from_secs(61));
            assert!(b.admit(old).is_err());
            assert_eq!(b.rx, 1);
            b.admit(a.authenticate(frame()).unwrap()).unwrap();
            assert_eq!(other_b.rx, 1);
        }
        #[test]
        pub(crate) fn more_than_4096_frames_at_fixed_time_have_constant_session_storage() {
            let clock =
                racer_io::SimClock::new_at(71, Instant::now(), std::time::SystemTime::now());
            let environment = clock.ctx(0);
            let env = racer_io::Env::new(racer_io::Driver::Uring, environment.clone());
            let (mut a, mut b) = pair(&env);
            let bytes = std::mem::size_of_val(&a) + std::mem::size_of_val(&b);
            for sequence in 1..=5000 {
                let h = a.authenticate(frame()).unwrap();
                assert_eq!(number(&h, "racer-sequence").unwrap(), sequence);
                b.admit(h).unwrap();
                assert_eq!(b.rx, sequence);
                assert_eq!(a.tx, sequence);
                assert_eq!(std::mem::size_of_val(&a) + std::mem::size_of_val(&b), bytes);
            }
            assert_eq!(clock.elapsed(), Duration::ZERO);
        }
        #[test]
        fn concurrent_workers_complete_independent_connection_handshakes() {
            let workers: Vec<_> = (0..4)
                .map(|_| {
                    std::thread::spawn(
                        loopback_mutual_authentication_pool_reuse_and_fresh_reconnect,
                    )
                })
                .collect();
            for worker in workers {
                worker.join().unwrap();
            }
        }
        #[test]
        fn loopback_mutual_authentication_pool_reuse_and_fresh_reconnect() {
            let env = racer_io::Env::host();
            let n = crate::test_support::security::network(&env, 2);
            let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
                crate::test_support::cluster::config(false).limits,
            )));
            let reactor = Rc::new(Reactor::new(admission.clone(), &env));
            let io = crate::http::new_io(
                reactor.clone(),
                Codec::new(MAX_ENVELOPE_HEAD),
                admission.clone(),
                u64::MAX,
            );
            let pool = crate::http::new_pool(reactor.clone(), admission.clone(), 2);
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let endpoint = Endpoint::Peer(listener.local_addr().unwrap().to_string());
            let listener = Rc::new(racer_io::ring::Descriptor::from(listener));
            let scope =
                RequestScope::host(RequestId([1; 16]), Instant::now() + Duration::from_secs(30))
                    .unwrap();
            let mut previous_id = None;
            for _ in 0..2 {
                let client = async {
                    let conn = pool.checkout(&endpoint, &scope).await?;
                    connect(&io, conn, n[0].clone(), n[1].node(), &scope).await
                };
                let server = async {
                    let fd = reactor.accept(listener.clone(), &scope).await?;
                    let conn = crate::http::from_accepted(fd, &admission)?;
                    accept(&io, conn, n[1].clone(), &scope).await
                };
                let (mut client, mut server) =
                    drive(&reactor, async { futures::try_join!(client, server) }).unwrap();
                let id = client.state().session.as_ref().unwrap().id;
                assert_eq!(id, server.state().session.as_ref().unwrap().id);
                assert_ne!(Some(id), previous_id);
                previous_id = Some(id);
                for sequence in 1..=3 {
                    let exchange = async {
                        let response = io.exchange_head(client, frame(), &scope).await?;
                        let mut conn = response.connection;
                        conn.finish_exchange()?;
                        Ok::<_, Error>(conn)
                    };
                    let respond = async {
                        let received = io.receive_head(server, &scope).await?;
                        let mut response = frame();
                        response.start = StartLine::Response { status: 200 };
                        let mut conn = io
                            .send_head(received.connection, response, &scope)
                            .await?
                            .connection;
                        conn.finish_exchange()?;
                        Ok::<_, Error>(conn)
                    };
                    (client, server) =
                        drive(&reactor, async { futures::try_join!(exchange, respond) }).unwrap();
                    assert_eq!(client.state().session.as_ref().unwrap().rx, sequence);
                    drop(client);
                    client = drive(&reactor, pool.checkout(&endpoint, &scope)).unwrap();
                    assert_eq!(client.state().session.as_ref().unwrap().id, id);
                    assert_eq!(client.state().session.as_ref().unwrap().tx, sequence);
                }
                client.poison();
                drop(client);
                drop(server);
            }
            pool.close();
            assert_eq!(admission.used(ResourceClass::Connection), 0);
        }
        #[test]
        pub(crate) fn signed_challenges_bind_both_identities_protocol_and_fresh_randomness() {
            let env = racer_io::Env::host();
            let n = crate::test_support::security::network(&env, 3);
            let a = random().unwrap();
            let b = random().unwrap();
            assert_ne!(a, random().unwrap());
            assert_ne!(
                transcript(n[0].node(), n[1].node(), &a, &b),
                transcript(n[1].node(), n[0].node(), &a, &b)
            );
            let reply =
                peer_wire::test_util::session_head(&n[1], n[0].node(), "challenge", &a, &b, true)
                    .unwrap();
            let (_, x, y) = peer_wire::test_util::verify_session(
                &n[0],
                clone_head(&reply),
                Some(n[1].node()),
                "challenge",
                true,
            )
            .unwrap();
            assert_eq!((x, y), (a, b));
            assert!(
                peer_wire::test_util::verify_session(
                    &n[0],
                    clone_head(&reply),
                    Some(n[2].node()),
                    "challenge",
                    true
                )
                .is_err()
            );
            assert!(
                peer_wire::test_util::verify_session(
                    &n[0],
                    clone_head(&reply),
                    Some(n[1].node()),
                    "ready",
                    true
                )
                .is_err()
            );
            for field in [
                "racer-client-challenge",
                "racer-server-challenge",
                "racer-receiver",
                "racer-profile",
            ] {
                let mut bad = clone_head(&reply);
                bad.headers
                    .iter_mut()
                    .find(|h| h.name == field)
                    .unwrap()
                    .value[0] ^= 1;
                assert!(
                    peer_wire::test_util::verify_session(
                        &n[0],
                        bad,
                        Some(n[1].node()),
                        "challenge",
                        true
                    )
                    .is_err()
                );
            }
        }
        #[test]
        fn handshake_codec_bounds() {
            let env = racer_io::Env::host();
            let n = crate::test_support::security::network(&env, 2);
            let h = peer_wire::test_util::session_head(
                &n[1],
                n[0].node(),
                "challenge",
                &random().unwrap(),
                &random().unwrap(),
                true,
            )
            .unwrap();
            let codec = Codec::new(65536);
            let bytes = codec.encode_head(&h).unwrap();
            for end in 0..bytes.len() {
                assert!(codec.decode_head(&bytes[..end]).unwrap().is_none());
            }
            for value in [vec![0; 65537], vec![255; 4], vec![0; 3]] {
                let mut bad = clone_head(&h);
                bad.headers
                    .iter_mut()
                    .find(|h| h.name == "racer-certificates")
                    .unwrap()
                    .value = binary(&value).into_bytes();
                assert!(
                    peer_wire::test_util::verify_session(
                        &n[0],
                        bad,
                        Some(n[1].node()),
                        "challenge",
                        true
                    )
                    .is_err()
                );
            }
            let mut extra = clone_head(&h);
            push(&mut extra, "racer-extra", 1);
            assert!(
                peer_wire::test_util::verify_session(
                    &n[0],
                    extra,
                    Some(n[1].node()),
                    "challenge",
                    true
                )
                .is_err()
            );
        }
        #[test]
        fn socket_admission_rejects_replay_before_dispatch_and_closes_pool_slot() {
            use racer_io::ring::IoBuffer;
            let env = racer_io::Env::host();
            let n = crate::test_support::security::network(&env, 2);
            let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
                crate::test_support::cluster::config(false).limits,
            )));
            let reactor = Rc::new(Reactor::new(admission.clone(), &env));
            let io = crate::http::new_io(reactor.clone(), Codec::new(65536), admission.clone(), 0);
            let scope =
                RequestScope::host(RequestId([2; 16]), Instant::now() + Duration::from_secs(10))
                    .unwrap();
            let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
            let a = crate::http::from_accepted(a.into(), &admission).unwrap();
            let b = crate::http::from_accepted(b.into(), &admission).unwrap();
            let (mut a, mut b) = drive(&reactor, async {
                futures::try_join!(
                    connect(&io, a, n[0].clone(), n[1].node(), &scope),
                    accept(&io, b, n[1].clone(), &scope)
                )
            })
            .unwrap();
            let valid = a
                .state_mut()
                .session
                .as_mut()
                .unwrap()
                .authenticate(frame())
                .unwrap();
            let bytes = Codec::new(65536).encode_head(&valid).unwrap();
            let mut dispatches = 0;
            for replay in [false, true] {
                let mut buffer = io.buffer(bytes.len()).unwrap();
                buffer.bytes_mut().unwrap().copy_from_slice(&bytes);
                let send = reactor.send(a.socket(), buffer, a, &scope);
                let receive = io.receive_head(b, &scope);
                let (sent, received) = drive(&reactor, async { futures::join!(send, receive) });
                a = sent.unwrap().lease;
                if replay {
                    assert!(matches!(received, Err(Error::Replay)));
                    break;
                }
                b = received.unwrap().connection;
                dispatches += 1;
            }
            assert_eq!(dispatches, 1);
            drop(a);
            assert_eq!(admission.used(ResourceClass::Connection), 0);
        }
        /// A listener with no peer ingress slot answers the overload head in place of the
        /// challenge (`PeerServer::refuse`): the sender's handshake fails `Overloaded` at once
        /// and the connection is not pooled. Any other unsigned answer fails otherwise.
        #[test]
        fn handshake_reads_a_refusal_as_overloaded() {
            use std::io::Write;
            let env = racer_io::Env::host();
            let n = crate::test_support::security::network(&env, 2);
            let overloaded = Codec::new(65536)
                .encode_head(&peer_wire::overloaded_head())
                .unwrap();
            let mut other = peer_wire::overloaded_head();
            other.headers[0].value = b"1".to_vec();
            let other = Codec::new(65536).encode_head(&other).unwrap();
            for (answer, refused) in [(overloaded, true), (other, false)] {
                let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
                    crate::test_support::cluster::config(false).limits,
                )));
                let reactor = Rc::new(Reactor::new(admission.clone(), &env));
                let io =
                    crate::http::new_io(reactor.clone(), Codec::new(65536), admission.clone(), 0);
                let scope = RequestScope::host(
                    RequestId([4; 16]),
                    Instant::now() + Duration::from_secs(10),
                )
                .unwrap();
                let (a, mut b) = std::os::unix::net::UnixStream::pair().unwrap();
                b.write_all(&answer).unwrap();
                let a = crate::http::from_accepted(a.into(), &admission).unwrap();
                let result = drive(&reactor, connect(&io, a, n[0].clone(), n[1].node(), &scope));
                let error = result.err().unwrap();
                assert_eq!(error == Error::Overloaded, refused, "{error:?}");
                drive(&reactor, reactor.drain()).unwrap();
                assert_eq!(admission.used(ResourceClass::Connection), 0);
                drop(b);
            }
        }
        #[test]
        fn handshake_cancel_expiry_and_abandonment_retain_only_fenced_admissions() {
            let env = racer_io::Env::host();
            let n = crate::test_support::security::network(&env, 2);
            for end in ["cancel", "expiry", "drop"] {
                let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
                    crate::test_support::cluster::config(false).limits,
                )));
                let reactor = Rc::new(Reactor::new(admission.clone(), &env));
                reactor.init().unwrap();
                let io =
                    crate::http::new_io(reactor.clone(), Codec::new(65536), admission.clone(), 0);
                let scope = RequestScope::host(
                    RequestId([3; 16]),
                    Instant::now()
                        + if end == "expiry" {
                            Duration::from_millis(30)
                        } else {
                            Duration::from_secs(10)
                        },
                )
                .unwrap();
                let (socket, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
                let conn = crate::http::from_accepted(socket.into(), &admission).unwrap();
                let mut work = Box::pin(accept(&io, conn, n[1].clone(), &scope));
                let mut cx = Context::from_waker(futures::task::noop_waker_ref());
                assert!(work.as_mut().poll(&mut cx).is_pending());
                assert_eq!(admission.used(ResourceClass::Connection), 1);
                if end == "cancel" {
                    scope.cancel().unwrap();
                }
                if end != "drop" {
                    let result = drive(&reactor, work.as_mut());
                    assert!(matches!(
                        result,
                        Err(Error::Canceled | Error::DeadlineExceeded)
                    ));
                }
                drop(work);
                drive(&reactor, reactor.drain()).unwrap();
                assert_eq!(admission.used(ResourceClass::Connection), 0);
            }
        }
    }

    mod signature_tests {
        use super::*;
        use crate::test_support::security::clone_head;

        use crate::test_support::security::network;
        use crate::test_support::security::node;
        fn head(receiver: usize) -> MessageHead {
            let mut head = MessageHead {
                start: StartLine::Request {
                    method: "POST".into(),
                    target: "/racer/peer/v1".into(),
                },
                headers: Vec::new(),
            };
            push(&mut head, "racer-receiver", node(receiver).0);
            push(&mut head, "content-length", 0);
            push(&mut head, "racer-kind", "test");
            head
        }
        fn canonical_fixture(response: bool, fields: usize, value_bytes: usize) -> MessageHead {
            let mut head = head(1);
            if response {
                head.start = StartLine::Response { status: 200 };
            }
            push(&mut head, "racer-timestamp", "1700000000123");
            push(&mut head, "racer-signer", node(0).0);
            for i in (0..fields).rev() {
                push(
                    &mut head,
                    &format!("x-fixture-{i:02}"),
                    "a".repeat(value_bytes),
                );
            }
            let input = signature_input(&head).unwrap();
            push(&mut head, "signature-input", format!("racer={input}"));
            push(&mut head, "signature", "racer=:fixture:");
            head
        }
        /// Peer requests carry no cache-key MAC: a authenticated request verifies on
        /// its node certificate alone, also after every cache key is retired.
        #[test]
        fn requests_carry_no_cache_key_mac() {
            use racer_wire::control::*;
            let env = racer_io::Env::host();
            let network = network(&env, 2);
            let mut request = head(1);
            request
                .headers
                .iter_mut()
                .find(|h| h.name == "racer-kind")
                .unwrap()
                .value = b"request".to_vec();
            push(&mut request, "racer-cache", node(88).0);
            let authenticated = network[0].authenticate(request).unwrap();
            for name in ["racer-request-mac", "racer-mac-key"] {
                assert!(authenticated.head.unique(name).unwrap().is_none(), "{name}");
            }
            let keys = peer_wire::test_util::keys(&network[1]);
            keys.install(KeyringBundle {
                schema_version: racer_wire::control::KEYRING_SCHEMA_VERSION,
                cluster: keys.cluster().clone(),
                generation: BundleGeneration(2),
                peer_trust_roots: (*keys.peer_trust_roots().unwrap()).clone(),
                cache_keys: vec![],
            })
            .unwrap();
            assert!(network[1].verify_proof(authenticated).is_ok());
        }
        #[test]
        fn signature_base_preserves_order_case_and_rejects_invalid_components() {
            for response in [false, true] {
                let mut head = canonical_fixture(response, 8, 16);
                let expected = signature_base(&head).unwrap();
                assert_ne!(expected.last(), Some(&b'\n'));
                head.headers.reverse();
                for h in &mut head.headers {
                    h.name = h.name.to_ascii_uppercase();
                }
                assert_eq!(signature_base(&head).unwrap(), expected);
                for fault in [
                    "duplicate",
                    "duplicate-input",
                    "duplicate-signature",
                    "leading",
                    "trailing",
                    "control",
                    "newline",
                    "bad-name",
                    "timestamp",
                    "signer",
                    "missing-input",
                    "coverage",
                    "oversized",
                ] {
                    let mut head = canonical_fixture(response, 8, 16);
                    match fault {
                        "duplicate" => push(&mut head, "X-Fixture-00", "duplicate"),
                        "duplicate-input" => push(&mut head, "Signature-Input", "duplicate"),
                        "duplicate-signature" => push(&mut head, "Signature", "duplicate"),
                        "missing-input" => head.headers.retain(|h| h.name != "signature-input"),
                        _ => {
                            let (name, value) = match fault {
                                "leading" => ("x-fixture-00", b" leading".to_vec()),
                                "trailing" => ("x-fixture-00", b"trailing\t".to_vec()),
                                "control" => ("x-fixture-00", vec![0x7f]),
                                "newline" => ("x-fixture-00", b"x\r\ny".to_vec()),
                                "timestamp" => ("racer-timestamp", b"01700000000123".to_vec()),
                                "signer" => ("racer-signer", b"not-a-uuid".to_vec()),
                                "coverage" => ("signature-input", b"racer=()".to_vec()),
                                "oversized" => ("x-fixture-00", vec![b'a'; MAX_ENVELOPE_HEAD]),
                                "bad-name" => ("x-fixture-00", b"valid".to_vec()),
                                _ => unreachable!(),
                            };
                            let field = head.headers.iter_mut().find(|h| h.name == name).unwrap();
                            field.value = value;
                            if fault == "bad-name" {
                                field.name = "invalid name".into();
                            }
                        }
                    }
                    assert!(
                        signature_base(&head).is_err(),
                        "response={response} fault={fault}"
                    );
                }
            }
        }
        #[test]
        #[ignore = "release-only canonical signature-base construction benchmark, no cryptography"]
        fn signature_base_benchmark() {
            use std::hint::black_box;
            use std::time::Instant;
            // This ignored benchmark must fail at runtime, not prevent debug builds.
            #[allow(clippy::assertions_on_constants)]
            {
                assert!(!cfg!(debug_assertions), "run with --release");
            }
            for (label, fields, value_bytes) in
                [("small", 0, 0), ("fields", 24, 64), ("envelope", 24, 4096)]
            {
                for response in [false, true] {
                    let head = canonical_fixture(response, fields, value_bytes);
                    let expected = signature_base(&head).unwrap();
                    const ITERATIONS: usize = 2000;
                    for sample in 0..6 {
                        let start = Instant::now();
                        for _ in 0..ITERATIONS {
                            black_box(signature_base(black_box(&head)).unwrap());
                        }
                        let elapsed = start.elapsed();
                        assert_eq!(signature_base(&head).unwrap(), expected);
                        if sample != 0 {
                            println!(
                                "signature_base case={label} response={response} fields={} base_bytes={} sample={sample} iterations={ITERATIONS} ns_per_op={:.0}",
                                head.headers.len(),
                                expected.len(),
                                elapsed.as_nanos() as f64 / ITERATIONS as f64
                            );
                        }
                    }
                }
            }
        }
        #[test]
        pub(crate) fn malformed_proof_fields_are_rejected() {
            let env = racer_io::Env::host();
            let n = network(&env, 2);
            let original = n[0].authenticate(head(1)).unwrap();
            let mut duplicate = clone_head(&original);
            push(&mut duplicate.head, "Racer-Kind", "test");
            assert!(n[1].verify_historical(&duplicate).is_err());
            let mut signer = clone_head(&original);
            push(&mut signer.head, "RACER-SIGNER", &n[0].node().0);
            assert!(n[1].verify_historical(&signer).is_err());
            n[1].verify_historical(&clone_head(&original)).unwrap();
        }
    }

    mod canonical_tests {
        use super::*;
        use std::time::Instant;

        #[test]
        fn object_hex_round_trip_and_rejections_preserve_boundary_errors() {
            let expected = ObjectId {
                cache: CacheId("11111111-1111-4111-8111-111111111111".into()),
                key: CacheKey(std::array::from_fn(|i| (i as u8) * 8)),
            };
            let mut head = MessageHead {
                start: StartLine::Response { status: 200 },
                headers: Vec::new(),
            };
            object_fields(&mut head, &expected).unwrap();
            assert_eq!(object(&head).unwrap(), expected);
            assert_eq!(
                field(&head, "racer-key").unwrap(),
                "0008101820283038404850586068707880889098a0a8b0b8c0c8d0d8e0e8f0f8"
            );
            for value in [
                "".to_owned(),
                "0".repeat(63),
                "0".repeat(65),
                "AB".repeat(32),
                format!("{}g0", "00".repeat(31)),
                format!("{} 0", "00".repeat(31)),
                format!("{}é", "00".repeat(31)),
            ] {
                head.headers
                    .iter_mut()
                    .find(|h| h.name == "racer-key")
                    .unwrap()
                    .value = value.into_bytes();
                assert_eq!(object(&head), Err(Error::InvalidRequest));
            }
        }

        #[test]
        fn untimed_scope_wire_deadline_is_bounded() {
            let env = racer_io::Env::host();
            let scope =
                crate::runtime::RequestScope::untimed(RequestId([7; 16]), racer_io::Clock::host())
                    .unwrap();
            let before = Instant::now();
            let encoded = encode_deadline(scope.clock(), scope.deadline).unwrap();
            let decoded = Deadline(peer_wire::decode_deadline(&env.ctx.clock, encoded).unwrap());
            assert!(decoded.0 <= Instant::now() + MAX_WIRE_DEADLINE_HORIZON);
            assert!(decoded.0 + Duration::from_secs(1) >= before + MAX_WIRE_DEADLINE_HORIZON);
            let near = Deadline(before + Duration::from_secs(30));
            assert_eq!(clamp_wire_deadline(near, before).0, near.0);
        }
        #[test]
        fn canonical_binary_numbers_node_lists_and_deadline_round_trip() {
            let env = racer_io::Env::host();
            assert_eq!(binary(&[0, 1, 255]), "AAH/");
            assert!(decode_binary(b"YQ").is_err());
            assert!(decode_binary(b"YR==").is_err());
            let mut head = MessageHead {
                start: StartLine::Response { status: 200 },
                headers: Vec::new(),
            };
            push(&mut head, "n", "01");
            assert!(number(&head, "n").is_err());
            let nodes = vec![
                crate::test_support::security::node(1),
                crate::test_support::security::node(2),
            ];
            assert_eq!(
                decode_nodes(crate::peer::protocol::nodes(&nodes).unwrap().as_bytes()).unwrap(),
                nodes
            );
            // Duplicates are rejected at encode time and at decode time.
            assert_eq!(
                crate::peer::protocol::nodes(&[nodes[0].clone(), nodes[0].clone()]),
                Err(peer_wire::Error::InvalidRequest)
            );
            let mut duplicate = Vec::new();
            for _ in 0..2 {
                duplicate.extend_from_slice(&(nodes[0].0.len() as u32).to_be_bytes());
                duplicate.extend_from_slice(nodes[0].0.as_bytes());
            }
            assert!(decode_nodes(binary(&duplicate).as_bytes()).is_err());
            let deadline = Deadline(Instant::now() + Duration::from_secs(30));
            let encoded = encode_deadline(&env.ctx.clock, deadline).unwrap();
            let decoded = Deadline(peer_wire::decode_deadline(&env.ctx.clock, encoded).unwrap());
            assert_eq!(encode_deadline(&env.ctx.clock, decoded).unwrap(), encoded);
            assert!(decoded.0 <= deadline.0);
            const { assert!(MAX_PROOF_HEAD <= MAX_HEAD) };
        }
    }
}
