//! Canonical peer heads, exchange proofs, and socket-owned session admission.
//!
//! Payload interpretation, credentials, topology selection, and telemetry belong
//! to callers. This crate implements the Racer peer wire profile without importing
//! its application model. Ed25519 signs only the session handshake; every later
//! head is authenticated by the session MAC, and a proof inside it is attributed
//! to the session peer that carried it.

mod chains;
pub mod control;
pub mod forwarding;
pub mod link;
mod session;
#[cfg(test)]
mod tests;

pub use chains::{Carrier, Chain, MAX_CHAIN_BYTES, fingerprint, resolve};
pub use session::{Context, Session, accept, connect, install_session};

/// Test-only inspection and malformed-frame construction for adapter regressions.
#[cfg(feature = "test-util")]
pub mod test_util {
    use super::*;

    /// Borrow identity ownership for application key-rotation fixtures.
    pub fn keys(signatures: &Signatures) -> Rc<Keyring> {
        signatures.keys.clone()
    }

    /// Construct a canonical signature input for a malformed-frame fixture.
    pub fn signature_input(head: &MessageHead) -> Result<String> {
        super::signature_input(head)
    }

    /// Construct the exact RFC 9421 base for byte-vector fixtures.
    pub fn signature_base(head: &MessageHead) -> Result<Vec<u8>> {
        super::signature_base(head)
    }

    /// Attribute a proof to `node` as if its session peer were `node`.
    pub fn peer(node: &NodeId) -> Peer {
        Peer::new(node.clone())
    }

    pub use crate::chains::test_util::*;
    pub use crate::session::test_util::*;
}

use base64::{Engine, engine::general_purpose::STANDARD};
use http1::{Header, MessageHead, StartLine};
use racer_crypto::identity::{CertificateVerifier, Certificates, Keyring, VerifiedPeer};
use racer_wire::control::NodeId;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Failures contain no signed fields, credentials, or body bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The canonical wire representation is invalid.
    InvalidRequest,
    /// The encoded HTTP head exceeds its bound.
    HeaderTooLarge,
    /// Identity or field authentication failed.
    Unauthorized,
    /// A timestamp or session sequence is not admissible.
    Replay,
    /// The operation or retained authority expired.
    DeadlineExceeded,
    /// A route exceeded its monotonic limits.
    HopBudgetExhausted,
    /// Entropy is unavailable.
    Unavailable,
    /// Preserve the identity component's failure classification.
    Identity(racer_crypto::identity::Error),
    /// Preserve the runtime component's failure classification.
    Runtime(racer_io::Error),
}

/// A bounded wire mechanism result.
pub type Result<T> = std::result::Result<T, Error>;

impl From<http1::Error> for Error {
    fn from(value: http1::Error) -> Self {
        match value {
            http1::Error::Malformed => Self::InvalidRequest,
            http1::Error::HeadTooLarge => Self::HeaderTooLarge,
        }
    }
}

impl From<racer_crypto::identity::Error> for Error {
    fn from(value: racer_crypto::identity::Error) -> Self {
        Self::Identity(value)
    }
}

impl From<racer_io::Error> for Error {
    fn from(value: racer_io::Error) -> Self {
        Self::Runtime(value)
    }
}

/// Opaque field syntax used by the retained peer profile.
pub struct Opaque;

impl http1::Opaque for Opaque {
    const NAMES: &'static [&'static str] = &["authorization", "racer-metadata"];
}

type Codec = http1::Codec<Opaque>;

/// Caller-owned identities: they sign the session handshake and stamp
/// exchange proofs with the local node.
pub struct Signatures {
    keys: Rc<Keyring>,

    certificates: Rc<Certificates>,

    /// Worker clock and entropy for timestamps, deadlines, and challenges.
    ctx: racer_io::WorkerCtx,

    /// The local identity's chain, reused while the identity keeps it.
    local: std::cell::RefCell<Option<Arc<Chain>>>,
}

/// A node authenticated by a session handshake, or this node itself.
///
/// ```compile_fail
/// let peer = peer_wire::Peer { node: racer_wire::control::NodeId("forged".into()) };
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Peer {
    node: NodeId,
}

impl Peer {
    pub(crate) fn new(node: NodeId) -> Self {
        Self { node }
    }

    /// The authenticated node.
    pub fn node(&self) -> &NodeId {
        &self.node
    }
}

/// An exchange proof: the exact logical HTTP fields of one request, response
/// or control phase, excluding payload bytes. It carries no signature; the
/// session MAC of the head that carries it authenticates it.
pub struct SignedHead {
    /// Exact HTTP fields carried by the proof.
    pub head: MessageHead,

    /// Not on the wire: the node that produced the proof, set by the local
    /// stamp or, when decoded, by the carrying session. Verification requires
    /// it and checks it against the `racer-signer` field.
    pub peer: Option<Peer>,
}

/// An attributed proof and its authenticated producer.
pub struct VerifiedHead {
    signed: SignedHead,

    peer: Peer,
}

impl VerifiedHead {
    /// Borrow the authenticated head without permitting mutation.
    pub fn signed(&self) -> &SignedHead {
        &self.signed
    }

    /// Borrow the authenticated peer identity.
    pub fn peer(&self) -> &Peer {
        &self.peer
    }

    /// Consume authentication evidence into the original head and identity.
    pub fn into_parts(self) -> (SignedHead, Peer) {
        (self.signed, self.peer)
    }
}

/// The proof of one direct exchange, with no body interpretation.
pub struct ForwardedHead {
    /// Shared exact original proof retained by outstanding operations.
    pub original: Arc<SignedHead>,
}

impl Signatures {
    /// Bind worker-local identity owners.
    pub fn new(
        keys: Rc<Keyring>,
        certificates: Rc<Certificates>,
        ctx: racer_io::WorkerCtx,
    ) -> Self {
        Self {
            keys,
            certificates,
            ctx,
            local: Default::default(),
        }
    }

    /// Return the local identity's chain, re-encoding only after rotation.
    fn local_chain(
        &self,
        identity: &racer_crypto::identity::SigningIdentity,
    ) -> Result<Arc<Chain>> {
        let mut local = self.local.borrow_mut();
        if let Some(chain) = local.as_ref()
            && chain.certificates() == identity.certificate_chain()
        {
            return Ok(chain.clone());
        }
        let chain = Chain::new(identity.certificate_chain())?;
        *local = Some(chain.clone());
        Ok(chain)
    }

    /// Worker clock and entropy used by this signer and its sessions.
    pub fn ctx(&self) -> &racer_io::WorkerCtx {
        &self.ctx
    }

    /// Clone the owned keyring and share the bounded certificate cache for
    /// verification on a crypto helper thread.
    pub fn for_offload(&self) -> (Keyring, CertificateVerifier) {
        ((*self.keys).clone(), self.certificates.for_offload())
    }

    /// Return the local authenticated node identity.
    pub fn node(&self) -> &NodeId {
        self.keys.node()
    }

    /// Stamp an exchange proof with this node as its producer. The carrying
    /// session authenticates it and admits it exactly once.
    pub fn sign(&self, mut head: MessageHead) -> Result<SignedHead> {
        if head
            .headers
            .iter()
            .any(|h| is_auth_field(&h.name) && !h.name.eq_ignore_ascii_case("racer-receiver"))
        {
            return Err(Error::InvalidRequest);
        }
        receiver(&head)?;
        uuid(&self.node().0)?;
        push(&mut head, "racer-signer", &self.node().0);
        Codec::new(MAX_SIGNED_HEAD).encode_head(&head)?;
        Ok(SignedHead {
            head,
            peer: Some(Peer::new(self.node().clone())),
        })
    }

    /// Sign a handshake head with Ed25519, carrying the signer's full chain.
    pub(crate) fn sign_handshake(&self, head: MessageHead) -> Result<MessageHead> {
        receiver(&head)?;
        let head = self.sign_fields(head)?;
        Codec::new(MAX_HEAD).encode_head(&head)?;
        Ok(head)
    }

    fn sign_fields(&self, mut head: MessageHead) -> Result<MessageHead> {
        let identity = self.keys.signing_identity()?;
        if identity.node() != self.node() {
            return Err(Error::Unauthorized);
        }
        let chain = self.local_chain(&identity)?;
        push(&mut head, "racer-profile", PROFILE);
        uuid(&self.keys.cluster().0)?;
        uuid(&self.node().0)?;
        push(&mut head, "racer-cluster", &self.keys.cluster().0);
        push(&mut head, "racer-signer", &self.node().0);
        push_binary(&mut head, "racer-certificate", chain.fingerprint());
        push_binary(&mut head, "racer-certificates", chain.encoded());
        push(
            &mut head,
            "racer-timestamp",
            millis(self.ctx.clock.wall_now())?,
        );
        let input = signature_input(&head)?;
        push(&mut head, "signature-input", format!("racer={input}"));
        let signature = identity.sign(&signature_base(&head)?)?;
        if signature.len() != 64 {
            return Err(Error::Unauthorized);
        }
        push(
            &mut head,
            "signature",
            format!("racer=:{}:", binary(&signature)),
        );
        Ok(head)
    }

    /// Check an attributed proof addressed to this node. The carrying session
    /// already authenticated and admitted it.
    pub fn verify_proof(&self, head: SignedHead) -> Result<VerifiedHead> {
        let peer = self.verify_historical(&head)?;
        if receiver(&head.head)? != *self.node() {
            return Err(Error::Unauthorized);
        }
        Ok(VerifiedHead { signed: head, peer })
    }

    /// Check that a proof names the producer it was attributed to and has no
    /// repeated field names.
    pub fn verify_historical(&self, signed: &SignedHead) -> Result<Peer> {
        let peer = signed.peer.as_ref().ok_or(Error::Unauthorized)?;
        let mut names: Vec<String> = signed
            .head
            .headers
            .iter()
            .map(|h| h.name.to_ascii_lowercase())
            .collect();
        names.sort_unstable();
        if names.windows(2).any(|w| w[0] == w[1]) {
            return Err(Error::Unauthorized);
        }
        if node_field(&signed.head, "racer-signer")? != *peer.node() {
            return Err(Error::Unauthorized);
        }
        Ok(peer.clone())
    }

    /// Revalidate retained request authority bounded by its original deadline.
    /// The caller must additionally retain its verified path and consumed deadline.
    pub fn verify_retained_request(&self, signed: &SignedHead, deadline: u64) -> Result<Peer> {
        if deadline <= millis(self.ctx.clock.wall_now())? {
            return Err(Error::DeadlineExceeded);
        }
        if field(&signed.head, "racer-kind")? != "request"
            || deadline > number(&signed.head, "racer-route-deadline")?
        {
            return Err(Error::Unauthorized);
        }
        self.verify_historical(signed)
    }

    /// The peer trust roots currently published; a new value means rotation.
    pub(crate) fn trust_roots(&self) -> Result<Arc<Vec<Vec<u8>>>> {
        self.keys.peer_trust_roots().map_err(Into::into)
    }

    /// Verify a retained handshake signature again under the current trust
    /// roots, without the freshness window.
    pub(crate) fn reverify(&self, proof: &session::Proof) -> Result<()> {
        self.certificates
            .verify_signed(
                proof.chain.certificates(),
                &proof.signer,
                &proof.base,
                &proof.signature,
            )
            .map(|_| ())
            .map_err(Into::into)
    }

    /// Verify one Ed25519-signed handshake head under the fresh-message window.
    pub(crate) fn verify_handshake(
        &self,
        head: &MessageHead,
        signature: &[u8],
        chain: &Chain,
    ) -> Result<VerifiedPeer> {
        if field(head, "racer-profile")? != PROFILE
            || field(head, "racer-cluster")? != self.keys.cluster().0
        {
            return Err(Error::Unauthorized);
        }
        uuid(&self.keys.cluster().0)?;
        let base = signature_base(head)?;
        if signature.len() != 64
            || field(head, "signature")? != format!("racer=:{}:", binary(signature))
        {
            return Err(Error::Unauthorized);
        }
        let signer = node_field(head, "racer-signer")?;
        if fingerprint(head)? != *chain.fingerprint() {
            return Err(Error::Unauthorized);
        }
        let timestamp = UNIX_EPOCH
            .checked_add(Duration::from_millis(number(head, "racer-timestamp")?))
            .ok_or(Error::Unauthorized)?;
        let now = self.ctx.clock.wall_now();
        if timestamp
            > now
                .checked_add(Duration::from_secs(5))
                .ok_or(Error::Unauthorized)?
            || now
                .duration_since(timestamp)
                .is_ok_and(|age| age >= Duration::from_secs(60))
        {
            return Err(Error::Replay);
        }
        self.certificates
            .verify_signed(chain.certificates(), &signer, &base, signature)
            .map_err(Into::into)
    }
}

/// Fields reserved exclusively to the authentication layer.
pub fn is_auth_field(name: &str) -> bool {
    [
        "signature-input",
        "signature",
        "racer-profile",
        "racer-cluster",
        "racer-signer",
        "racer-receiver",
        "racer-certificate",
        "racer-certificates",
        "racer-sequence",
        "racer-mac",
        "racer-timestamp",
    ]
    .iter()
    .any(|reserved| name.eq_ignore_ascii_case(reserved))
}

/// Parse a canonical UUID node field.
pub fn node_field(head: &MessageHead, name: &str) -> Result<NodeId> {
    let node = field(head, name)?;
    uuid(&node)?;
    Ok(NodeId(node))
}

/// Parse the signed immediate receiver.
pub fn receiver(head: &MessageHead) -> Result<NodeId> {
    node_field(head, "racer-receiver")
}

/// Covered components of one head, validated and indexed once per frame.
///
/// `fields` holds lowercased header names (excluding the signature fields)
/// sorted bytewise with their values; duplicate names are rejected here, so
/// each lookup is unique by construction.
struct Components<'a> {
    start: &'a StartLine,
    fields: Vec<(String, &'a [u8])>,
}

impl<'a> Components<'a> {
    fn new(head: &'a MessageHead) -> Result<Self> {
        // Full head validation (names, size, framing); not implied elsewhere on
        // the verify path.
        Codec::new(MAX_ENVELOPE_HEAD).encode_head(head)?;
        let mut fields = Vec::with_capacity(head.headers.len());
        for h in &head.headers {
            if h.value.first().is_some_and(|b| b.is_ascii_whitespace())
                || h.value.last().is_some_and(|b| b.is_ascii_whitespace())
                || h.value.iter().any(u8::is_ascii_control)
            {
                return Err(Error::Unauthorized);
            }
            fields.push((h.name.to_ascii_lowercase(), h.value.as_slice()));
        }
        fields.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        if fields.windows(2).any(|w| w[0].0 == w[1].0) {
            return Err(Error::Unauthorized);
        }
        fields.retain(|(name, _)| name != "signature" && name != "signature-input");
        Ok(Self {
            start: &head.start,
            fields,
        })
    }

    fn derived(&self) -> &'static [&'static str] {
        match self.start {
            StartLine::Request { .. } => &["@method", "@request-target"],
            StartLine::Response { .. } => &["@status"],
        }
    }

    fn signature_input(&self, head: &MessageHead) -> Result<String> {
        let timestamp = number(head, "racer-timestamp")? / 1000;
        let keyid = field(head, "racer-signer")?;
        uuid(&keyid)?;
        let mut out = String::with_capacity(160 + 24 * self.fields.len());
        out.push('(');
        let names = self
            .derived()
            .iter()
            .copied()
            .chain(self.fields.iter().map(|(n, _)| n.as_str()));
        for (i, name) in names.enumerate() {
            if i > 0 {
                out.push(' ');
            }
            out.push('"');
            out.push_str(name);
            out.push('"');
        }
        use std::fmt::Write as _;
        let _ = write!(
            out,
            ");created={timestamp};keyid=\"{keyid}\";alg=\"ed25519\";tag=\"{PROFILE}\""
        );
        Ok(out)
    }

    fn signature_base(&self, input: &str) -> Vec<u8> {
        let mut base = Vec::with_capacity(
            128 + input.len()
                + self
                    .fields
                    .iter()
                    .map(|(n, v)| n.len() + v.len() + 5)
                    .sum::<usize>(),
        );
        let line = |base: &mut Vec<u8>, name: &str, value: &[u8]| {
            base.push(b'"');
            base.extend_from_slice(name.as_bytes());
            base.extend_from_slice(b"\": ");
            base.extend_from_slice(value);
            base.push(b'\n');
        };
        match self.start {
            StartLine::Request { method, target } => {
                line(&mut base, "@method", method.as_bytes());
                line(&mut base, "@request-target", target.as_bytes());
            }
            StartLine::Response { status } => {
                line(&mut base, "@status", status.to_string().as_bytes());
            }
        }
        for (name, value) in &self.fields {
            line(&mut base, name, value);
        }
        base.extend_from_slice(b"\"@signature-params\": ");
        base.extend_from_slice(input.as_bytes());
        base
    }
}

fn signature_input(head: &MessageHead) -> Result<String> {
    Components::new(head)?.signature_input(head)
}

/// RFC 9421 section 2.5 signature base under the strict canonical peer profile.
fn signature_base(head: &MessageHead) -> Result<Vec<u8>> {
    let components = Components::new(head)?;
    let input = components.signature_input(head)?;
    let carried = field(head, "signature-input")?;
    if carried.strip_prefix("racer=") != Some(input.as_str()) {
        return Err(Error::Unauthorized);
    }
    Ok(components.signature_base(&input))
}

/// Bind the exact proof encoding without hashing payload bytes.
pub fn signed_digest(head: &SignedHead) -> Result<[u8; 32]> {
    let bytes = Codec::new(MAX_SIGNED_HEAD).encode_head(&head.head)?;
    let mut hash = Sha256::new();
    hash.update(b"racer-peer-v6/proof\0");
    hash.update((bytes.len() as u64).to_be_bytes());
    hash.update(bytes);
    Ok(hash.finalize().into())
}

/// Current framing version. Version 6 authenticates every head after the
/// handshake with the session MAC; proofs carry no signature.
pub const VERSION: &str = "6";
/// Current exchange target.
pub const REQUEST_TARGET: &str = "/racer/peer/v1/exchange";
/// Nodes on an exchange path: the requester and the responder.
pub const MAX_PATH: usize = 2;
/// Maximum retained HTTP head (one proof).
///
/// The largest request proof carries 8 KiB of metadata and 8 KiB of sealed
/// authorization, about 22 KiB in base64, plus fixed route and auth fields.
pub const MAX_SIGNED_HEAD: usize = 32 * 1024;
/// Padded base64 length of `n` bytes.
const fn base64_len(n: usize) -> usize {
    n.div_ceil(3) * 4
}
/// Outer session fields, framing, and the native control proof.
const OUTER_HEAD: usize = 16 * 1024;
/// Maximum expanded envelope and its outer authentication head: the proof
/// and the outer session fields.
pub const MAX_ENVELOPE_HEAD: usize = base64_len(MAX_SIGNED_HEAD) + 64 + OUTER_HEAD;
/// Canonical handshake signature profile tag.
pub const PROFILE: &str = "racer-peer-v3";
/// Maximum ordinary canonical field or head.
pub const MAX_HEAD: usize = 64 * 1024;
/// Maximum opaque payload admitted by this wire profile, including the AEAD tag.
pub const MAX_BODY: usize = 16 * 1024 * 1024 + 16;

/// Reject noncanonical UUID spelling at the trust boundary.
pub fn uuid(value: &str) -> Result<()> {
    if !racer_wire::control::valid_uuid(value) {
        return Err(Error::InvalidRequest);
    }
    Ok(())
}
/// Encode padded standard base64.
pub fn binary(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}
/// Decode only canonical, bounded padded standard base64.
pub fn decode_binary(value: &[u8]) -> Result<Vec<u8>> {
    if value.len() > MAX_HEAD {
        return Err(Error::InvalidRequest);
    }
    let bytes = STANDARD.decode(value).map_err(|_| Error::Unauthorized)?;
    if binary(&bytes).as_bytes() != value {
        return Err(Error::Unauthorized);
    }
    Ok(bytes)
}
/// Read one bounded UTF-8 field, rejecting duplicates and absence.
pub fn field(head: &MessageHead, name: &str) -> Result<String> {
    let value = head.unique(name)?.ok_or(Error::Unauthorized)?;
    if value.len() > MAX_HEAD {
        return Err(Error::InvalidRequest);
    }
    String::from_utf8(value.to_vec()).map_err(|_| Error::Unauthorized)
}
/// Read an unsigned integer in minimal decimal spelling.
pub fn number(head: &MessageHead, name: &str) -> Result<u64> {
    let value = field(head, name)?;
    let n: u64 = value.parse().map_err(|_| Error::Unauthorized)?;
    if n.to_string() != value {
        return Err(Error::Unauthorized);
    }
    Ok(n)
}
/// Append one field without normalizing its value.
pub fn push(head: &mut MessageHead, name: &str, value: impl ToString) {
    head.headers.push(Header {
        name: name.into(),
        value: value.to_string().into_bytes(),
    });
}
/// Append a canonical binary field.
pub fn push_binary(head: &mut MessageHead, name: &str, bytes: &[u8]) {
    push(head, name, binary(bytes));
}
/// Map a wall-clock timestamp to canonical milliseconds.
pub fn millis(time: SystemTime) -> Result<u64> {
    racer_io::ctx::unix_millis(time).map_err(Into::into)
}
/// Encode a deadline using `clock`'s stable anchor.
pub fn encode_deadline(clock: &racer_io::Clock, deadline: Instant) -> Result<u64> {
    racer_io::ctx::instant_to_unix_millis(deadline, clock.anchor()).map_err(Into::into)
}
/// Decode a deadline through `clock`'s stable anchor without renewing its
/// authority at each hop.
pub fn decode_deadline(clock: &racer_io::Clock, value: u64) -> Result<Instant> {
    racer_io::ctx::unix_millis_to_instant(value, clock.anchor()).map_err(Into::into)
}
/// Encode a bounded node list with big-endian length prefixes and padded base64.
pub fn nodes(nodes: &[NodeId]) -> Result<String> {
    if nodes.len() > MAX_PATH {
        return Err(Error::HopBudgetExhausted);
    }
    let mut bytes = Vec::new();
    for (index, node) in nodes.iter().enumerate() {
        uuid(&node.0)?;
        if nodes[..index].contains(node) {
            return Err(Error::InvalidRequest);
        }
        bytes.extend_from_slice(&(node.0.len() as u32).to_be_bytes());
        bytes.extend_from_slice(node.0.as_bytes());
    }
    Ok(binary(&bytes))
}
/// Decode a canonical node list, rejecting duplicates and malformed framing.
pub fn decode_nodes(value: &[u8]) -> Result<Vec<NodeId>> {
    let bytes = decode_binary(value)?;
    let mut reader = racer_wire::codec::Reader::new(&bytes, racer_wire::codec::Endian::Big);
    let mut result = Vec::new();
    while !reader.remaining().is_empty() {
        if result.len() >= MAX_PATH {
            return Err(Error::Unauthorized);
        }
        let node = reader
            .length_prefixed(256)
            .map_err(|_| Error::Unauthorized)?;
        if node.is_empty() {
            return Err(Error::Unauthorized);
        }
        let node = NodeId(String::from_utf8(node.to_vec()).map_err(|_| Error::Unauthorized)?);
        uuid(&node.0)?;
        if result.contains(&node) {
            return Err(Error::Unauthorized);
        }
        result.push(node);
    }
    Ok(result)
}

/// Compare all logical fields, optionally excluding the fixed route schema.
pub fn agrees(actual: &MessageHead, expected: &MessageHead, ignore_route: bool) -> Result<()> {
    fn start(head: &MessageHead) -> String {
        match &head.start {
            StartLine::Request { method, target } => format!("{method} {target}"),
            StartLine::Response { status } => status.to_string(),
        }
    }
    let fields = |head: &MessageHead| -> Result<std::collections::BTreeMap<String, Vec<u8>>> {
        let mut map = std::collections::BTreeMap::new();
        for h in &head.headers {
            let name = h.name.to_ascii_lowercase();
            if is_auth_field(&name)
                || (ignore_route
                    && matches!(
                        name.as_str(),
                        "racer-route-membership"
                            | "racer-route-request"
                            | "racer-route-attempt"
                            | "racer-route-destination"
                            | "racer-route-attempts"
                            | "racer-route-deadline"
                    ))
            {
                continue;
            }
            if map.insert(name, h.value.clone()).is_some() {
                return Err(Error::Unauthorized);
            }
        }
        Ok(map)
    };
    if start(actual) != start(expected) || fields(actual)? != fields(expected)? {
        return Err(Error::Unauthorized);
    }
    Ok(())
}

/// Encode framing only, retaining the exact original proof.
pub fn encode_envelope(
    authentication: &ForwardedHead,
    response: bool,
    body_length: usize,
) -> Result<MessageHead> {
    if body_length > MAX_BODY || (!response && body_length != 0) {
        return Err(Error::InvalidRequest);
    }
    let mut headers = vec![
        Header {
            name: "racer-peer-version".into(),
            value: VERSION.as_bytes().to_vec(),
        },
        Header {
            name: "content-length".into(),
            value: body_length.to_string().into_bytes(),
        },
        Header {
            name: "racer-original".into(),
            value: encode_signed(&authentication.original)?,
        },
    ];
    if !response {
        headers.push(Header::new("host", b""));
    }
    let head = MessageHead {
        start: if response {
            StartLine::Response { status: 200 }
        } else {
            StartLine::Request {
                method: "POST".into(),
                target: REQUEST_TARGET.into(),
            }
        },
        headers,
    };
    Codec::new(MAX_ENVELOPE_HEAD).encode_head(&head)?;
    Ok(head)
}

/// Status of the unsigned answer to a request its holder could not verify for overload.
pub const OVERLOADED_STATUS: u16 = 429;

/// The unsigned overload answer: status [`OVERLOADED_STATUS`] and an empty body. A holder sends
/// it when it sheds a request before verifying it, for example with its crypto queue full. It
/// carries nothing from the request and costs no key operation, so it reveals only that the
/// holder is busy, which closing the connection would reveal as well.
pub fn overloaded_head() -> MessageHead {
    MessageHead {
        start: StartLine::Response {
            status: OVERLOADED_STATUS,
        },
        headers: vec![Header {
            name: "content-length".into(),
            value: b"0".to_vec(),
        }],
    }
}

/// Whether `head` is exactly [`overloaded_head`]. Anything else keeps the signed envelope path.
pub fn is_overloaded(head: &MessageHead) -> bool {
    matches!(
        head.start,
        StartLine::Response {
            status: OVERLOADED_STATUS
        }
    ) && matches!(
        head.headers.as_slice(),
        [Header { name, value }] if name.eq_ignore_ascii_case("content-length") && value == b"0"
    )
}

/// Decode framing and attribute the proof to its carrier, normally the session
/// that admitted the message. Callers separately verify proofs.
pub fn decode_envelope(
    head: MessageHead,
    response: bool,
    carrier: &dyn Carrier,
) -> Result<(ForwardedHead, usize)> {
    match (&head.start, response) {
        (StartLine::Request { method, target }, false)
            if method == "POST" && target == REQUEST_TARGET => {}
        (StartLine::Response { status: 200 }, true) => {}
        _ => return Err(Error::InvalidRequest),
    }
    let mut original = None;
    let mut version = false;
    let mut length = None;
    let mut seen = BTreeSet::new();
    let mut total = 0usize;
    for header in head.headers {
        total = total
            .checked_add(header.name.len())
            .and_then(|n| n.checked_add(header.value.len()))
            .ok_or(Error::InvalidRequest)?;
        if total > MAX_ENVELOPE_HEAD {
            return Err(Error::InvalidRequest);
        }
        let name = header.name.to_ascii_lowercase();
        if !seen.insert(name.clone()) {
            return Err(Error::InvalidRequest);
        }
        match name.as_str() {
            "racer-peer-version" => {
                if header.value != VERSION.as_bytes() {
                    return Err(Error::InvalidRequest);
                }
                version = true;
            }
            "content-length" => {
                let text = std::str::from_utf8(&header.value).map_err(|_| Error::InvalidRequest)?;
                let parsed = text.parse::<usize>().map_err(|_| Error::InvalidRequest)?;
                if text != parsed.to_string() {
                    return Err(Error::InvalidRequest);
                }
                length = Some(parsed);
            }
            "racer-original" => {
                let mut proof = decode_signed(&header.value)?;
                resolve(&mut proof, carrier)?;
                original = Some(Arc::new(proof));
            }
            "connection" | "host" => {}
            _ => return Err(Error::InvalidRequest),
        }
    }
    let length = length.ok_or(Error::InvalidRequest)?;
    if !version || length > MAX_BODY || (!response && length != 0) {
        return Err(Error::InvalidRequest);
    }
    Ok((
        ForwardedHead {
            original: original.ok_or(Error::InvalidRequest)?,
        },
        length,
    ))
}

/// Frame one proof's exact HTTP head in padded base64.
pub fn encode_signed(head: &SignedHead) -> Result<Vec<u8>> {
    let bytes = Codec::new(MAX_SIGNED_HEAD).encode_head(&head.head)?;
    Ok(STANDARD.encode(bytes).into_bytes())
}

/// Decode exactly one bounded proof head, rejecting trailing bytes. The proof
/// stays unattributed until [`resolve`] consults the carrier.
pub fn decode_signed(bytes: &[u8]) -> Result<SignedHead> {
    if bytes.len() > base64_len(MAX_SIGNED_HEAD) {
        return Err(Error::InvalidRequest);
    }
    let decoded = STANDARD.decode(bytes).map_err(|_| Error::InvalidRequest)?;
    if STANDARD.encode(&decoded).as_bytes() != bytes || decoded.is_empty() {
        return Err(Error::InvalidRequest);
    }
    let (head, consumed) = Codec::new(MAX_SIGNED_HEAD)
        .decode_head(&decoded)?
        .ok_or(Error::InvalidRequest)?;
    if consumed != decoded.len() {
        return Err(Error::InvalidRequest);
    }
    Ok(SignedHead { head, peer: None })
}
