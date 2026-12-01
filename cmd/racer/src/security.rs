//! XAES-256-GCM page adapter, canonical AAD, and fresh cryptographic nonces.

use crate::admission::AdmissionPolicy;
use crate::admission::ResourceClass;
use crate::error::Error;
use crate::error::Operation;
use crate::error::Result;
use crate::memory::BufferPool;
use crate::memory::CiphertextPage;
use crate::memory::PlaintextBuffer;
use crate::memory::VerifiedBytes;
use crate::memory::VerifiedPage;
use crate::model::AttemptId;
use crate::model::MAX_FIELD_BYTES;
use crate::model::Nonce;
use crate::model::ObjectId;
use crate::model::PageEnvelope;
use crate::model::PageId;
use crate::model::RequestId;
use crate::model::WorkerId;
use crate::runtime::RequestScope;
use crate::telemetry::AeadFailure;
use racer_crypto::TAG_LEN;
use racer_crypto::identity::KeyLease;
use racer_crypto::identity::KeyPurpose;
use racer_crypto::identity::Keyring;
use racer_io::ring::IoBuffer;
use racer_io::xthread::offload;
use racer_wire::control::KeyId;
use std::cell::Cell;
use std::cell::RefCell;
use std::fmt;
use std::num::NonZeroUsize;
use std::ops::Deref;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::task::Context;
use std::task::Poll;
use std::task::Waker;
use zeroize::Zeroizing;

impl From<racer_crypto::identity::Error> for crate::error::Error {
    fn from(error: racer_crypto::identity::Error) -> Self {
        match error {
            racer_crypto::identity::Error::InvalidRequest => Self::InvalidRequest,
            racer_crypto::identity::Error::InvalidConfiguration => Self::InvalidConfiguration,
            racer_crypto::identity::Error::Unauthorized => Self::Unauthorized,
            racer_crypto::identity::Error::Unavailable => Self::Unavailable,
            racer_crypto::identity::Error::MissingKey => Self::MissingKey,
            racer_crypto::identity::Error::CorruptRecord => Self::CorruptRecord,
        }
    }
}

// Request-scoped adapter context, deliberately absent from cache identities.
// Credentials travel encrypted across peers and as local origin headers, never
// in caches, checkpoints, logs, metrics, or durable retry queues.
pub const METADATA_HEADER: &str = "Racer-Metadata";
/// Sensitive bytes with redacted diagnostics and zeroization on drop. Not Clone.
pub struct Authorization {
    bytes: Zeroizing<Vec<u8>>,
}
impl Authorization {
    /// Validate HTTP field syntax/size without interpreting the credential scheme.
    pub fn from_header(bytes: &[u8]) -> Result<Self> {
        Ok(Self {
            bytes: opaque_bytes(bytes)?,
        })
    }
    /// Expose only for encryption or local adapter writes, never diagnostics.
    pub fn expose_for_origin(&self) -> &[u8] {
        self.bytes.as_slice()
    }
}
/// Preserve one bounded field value. The HTTP parser must reject duplicate fields.
pub struct OpaqueMetadata {
    bytes: Zeroizing<Vec<u8>>,
}
impl OpaqueMetadata {
    /// Preserve a validated field in independently owned zeroizing storage.
    pub fn from_header(bytes: &[u8]) -> Result<Self> {
        Ok(Self {
            bytes: opaque_bytes(bytes)?,
        })
    }
    pub fn as_header(&self) -> &[u8] {
        self.bytes.as_slice()
    }
}
/// Reject invalid field bytes before allocating sensitive storage.
fn opaque_bytes(bytes: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    if bytes.is_empty()
        || bytes.len() > MAX_FIELD_BYTES
        || bytes.first() == Some(&b' ')
        || bytes.last() == Some(&b' ')
        || bytes.iter().any(|&byte| byte < 0x20 || byte == 0x7f)
    {
        return Err(Error::InvalidRequest);
    }
    Ok(Zeroizing::new(bytes.to_vec()))
}
impl fmt::Debug for Authorization {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Authorization([redacted])")
    }
}
impl fmt::Debug for OpaqueMetadata {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("OpaqueMetadata([redacted])")
    }
}
/// One request owns the raw context and lends it to origin writes and sealing.
/// Retrying/fanning out must not require duplicating secrets:
/// ```compile_fail
/// use racer::security::OriginContext;
/// fn duplicate(origin: OriginContext) { let _copy = origin.clone(); }
/// ```
pub struct OriginContext {
    pub object: ObjectId,
    pub metadata: Option<OpaqueMetadata>,
    pub authorization: Option<Authorization>,
}
impl fmt::Debug for OriginContext {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("OriginContext([redacted])")
    }
}
/// Separate AEAD domain from pages. Bind request/attempt/object/metadata with
/// canonical AAD; retries reseal with fresh nonces rather than change bound fields.
/// Eligible origin-fetching nodes can open this cache-scoped credential envelope.
pub struct EncryptedAuthorization {
    pub key_id: KeyId,
    pub nonce: Nonce,
    pub ciphertext: Vec<u8>,
}
impl fmt::Debug for EncryptedAuthorization {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("EncryptedAuthorization([redacted])")
    }
}
/// Owned per-attempt envelope, with no borrow of raw context. Relays preserve it
/// unopened. Local quota and scope are never serialized on the wire.
/// ```compile_fail
/// use racer::security::PeerOriginContext;
/// fn duplicate(envelope: PeerOriginContext) { let _copy = envelope.clone(); }
/// ```
/// Wire decoding must admit allocations before constructing this owner:
/// ```compile_fail
/// use racer::{security::PeerOriginContext, model::{ObjectId, RequestId, AttemptId}};
/// fn uncharged(object: ObjectId, request: RequestId, attempt: AttemptId) {
///     let _envelope = PeerOriginContext { object, request, attempt, metadata: None, authorization: None };
/// }
/// ```
pub struct PeerOriginContext {
    pub object: ObjectId,
    pub request: RequestId,
    pub attempt: AttemptId,
    pub metadata: Option<OpaqueMetadata>,
    pub authorization: Option<EncryptedAuthorization>,
    /// Retain field allocation charges until transport I/O is fenced.
    pub(crate) reservation: flow_control::Charge<AdmissionPolicy>,
    pub(crate) scope: RequestScope,
}
impl PeerOriginContext {
    /// Original deadline/shared cancellation, never reset by retry or fanout.
    pub fn scope(&self) -> &RequestScope {
        &self.scope
    }
}

/// A fresh AEAD nonce from `rng`, which must be cryptographically secure
/// outside simulation ([`racer_io::Rng::os`] in production).
pub(crate) fn fresh_nonce(rng: &racer_io::Rng) -> Result<Nonce> {
    let mut nonce = [u8::default(); 24];
    rng.fill(&mut nonce).map_err(|_| Error::Unavailable)?;
    Ok(Nonce(nonce))
}
pub(crate) fn field(out: &mut Vec<u8>, value: &[u8]) -> Result<()> {
    let length = u32::try_from(value.len()).map_err(|_| Error::InvalidRequest)?;
    out.extend_from_slice(&length.to_be_bytes());
    out.extend_from_slice(value);
    Ok(())
}
/// Page AAD as borrowed parts plus small stack scalars, so tag checks can
/// stream it into GHASH without building a per-page buffer.
///
/// Layout: domain, cipher:u32 BE, cache(length:u32 BE, bytes), exact object key,
/// quoted ETag(length:u32 BE, bytes), page:u64 BE, page size:u32 BE, key ID,
/// nonce, lengths:u32 BE. The page size binds the page number's meaning: a page
/// claiming another size than it was sealed at fails authentication.
pub(crate) struct PageAad<'a> {
    envelope: &'a PageEnvelope,
    cipher: [u8; 4],
    cache_length: [u8; 4],
    etag_length: [u8; 4],
    number: [u8; 8],
    page_size: [u8; 4],
    plaintext_length: [u8; 4],
    ciphertext_length: [u8; 4],
}
impl<'a> PageAad<'a> {
    const DOMAIN: &'static [u8] = b"racer/page/aead/v2\0";

    pub(crate) fn new(envelope: &'a PageEnvelope) -> Result<Self> {
        envelope.validate()?;
        let cache = envelope.page.version.object.cache.0.as_bytes();
        let etag = envelope.page.version.etag.as_bytes();
        if !racer_crypto::identity::canonical_uuid(&envelope.page.version.object.cache.0)
            || etag.len() > crate::model::MAX_FIELD_BYTES
        {
            return Err(Error::CorruptRecord);
        }
        let length = |value: &[u8]| {
            u32::try_from(value.len())
                .map(u32::to_be_bytes)
                .map_err(|_| Error::InvalidRequest)
        };
        Ok(Self {
            envelope,
            cipher: (envelope.cipher as u32).to_be_bytes(),
            cache_length: length(cache)?,
            etag_length: length(etag)?,
            number: envelope.page.number.0.to_be_bytes(),
            // At most 16 MiB, so it always fits.
            page_size: u32::try_from(envelope.page_size.get())
                .map_err(|_| Error::CorruptRecord)?
                .to_be_bytes(),
            plaintext_length: envelope.plaintext_length.to_be_bytes(),
            ciphertext_length: envelope.ciphertext_length.to_be_bytes(),
        })
    }

    /// The AAD is the concatenation of these parts.
    pub(crate) fn parts(&self) -> [&[u8]; 13] {
        let envelope = self.envelope;
        [
            Self::DOMAIN,
            &self.cipher,
            &self.cache_length,
            envelope.page.version.object.cache.0.as_bytes(),
            &envelope.page.version.object.key.0,
            &self.etag_length,
            envelope.page.version.etag.as_bytes(),
            &self.number,
            &self.page_size,
            &envelope.key_id.0,
            &envelope.nonce.0,
            &self.plaintext_length,
            &self.ciphertext_length,
        ]
    }
}
/// The canonical page AAD bytes; see [`PageAad`] for the layout.
pub fn page_aad(envelope: &PageEnvelope) -> Result<Vec<u8>> {
    Ok(PageAad::new(envelope)?.parts().concat())
}
/// Run `f` over the canonical page AAD bytes, staged in a reused per-thread
/// buffer so the seal and open paths (whose AEAD API needs contiguous AAD) do
/// not allocate per page. Falls back to a fresh buffer if reentered.
fn with_page_aad<R>(envelope: &PageEnvelope, f: impl FnOnce(&[u8]) -> R) -> Result<R> {
    use std::cell::RefCell;
    thread_local! {
        static SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    }
    let aad = PageAad::new(envelope)?;
    let fill = |buffer: &mut Vec<u8>| {
        buffer.clear();
        for part in aad.parts() {
            buffer.extend_from_slice(part);
        }
    };
    SCRATCH.with(|scratch| match scratch.try_borrow_mut() {
        Ok(mut buffer) => {
            fill(&mut buffer);
            Ok(f(&buffer))
        }
        Err(_) => {
            let mut buffer = Vec::new();
            fill(&mut buffer);
            Ok(f(&buffer))
        }
    })
}
/// The stored AEAD tag: the last [`TAG_LEN`] ciphertext bytes, or zeros when
/// the ciphertext is shorter than a tag. Reads only the tag bytes.
fn stored_tag(ciphertext: &[u8]) -> [u8; TAG_LEN] {
    ciphertext
        .len()
        .checked_sub(TAG_LEN)
        .and_then(|start| ciphertext[start..].try_into().ok())
        .unwrap_or([0; TAG_LEN])
}
/// Verify a page's stored AEAD tag against its envelope without decrypting.
/// Length mismatches and tag mismatches are `CorruptRecord`; a key that does
/// not match the envelope is `MissingKey`.
fn verify_stored_tag(
    key: &racer_crypto::identity::KeyLease,
    ciphertext: &CiphertextPage,
) -> Result<()> {
    let envelope = ciphertext.envelope();
    let length = envelope.plaintext_length as usize;
    let bytes = ciphertext.bytes();
    if bytes.len() != envelope.ciphertext_length as usize
        || length.checked_add(TAG_LEN) != Some(bytes.len())
    {
        return Err(Error::CorruptRecord);
    }
    let cache = &envelope.page.version.object.cache;
    if key.cache() != cache || key.id() != envelope.key_id {
        return Err(Error::MissingKey);
    }
    let aad = PageAad::new(envelope)?;
    let (body, tag) = bytes.split_at(length);
    key.verify_page_tag(
        cache,
        envelope.key_id,
        &envelope.nonce.0,
        &aad.parts(),
        body,
        tag,
    )
    .map_err(|_| Error::CorruptRecord)
}
/// Called only on crypto for exact AEAD rejects or opt-in send samples. Reads
/// only the stored tag; never scans payload bytes.
pub(crate) fn capture_aead_failure(
    ciphertext: &CiphertextPage,
    aad: &[u8],
    request: RequestId,
    unix_millis: u64,
) -> AeadFailure {
    use sha2::Digest;
    use sha2::Sha256;
    let envelope = ciphertext.envelope();
    let mut hash = Sha256::new();
    hash.update(b"racer/diagnostic/page/v1\0");
    for field in [
        envelope.page.version.object.cache.0.as_bytes(),
        &envelope.page.version.object.key.0,
        envelope.page.version.etag.as_bytes(),
        &envelope.page.number.0.to_be_bytes(),
    ] {
        hash.update((field.len() as u64).to_be_bytes());
        hash.update(field);
    }
    AeadFailure {
        unix_millis,
        request,
        peer: ciphertext.provenance,
        page: hash.finalize().into(),
        number: envelope.page.number.0,
        key: envelope.key_id.0,
        nonce: envelope.nonce.0,
        plaintext: envelope.plaintext_length,
        ciphertext: envelope.ciphertext_length,
        aad: Sha256::digest(aad).into(),
        tag: stored_tag(ciphertext.bytes()),
    }
}

pub struct PageCrypto {
    keys: Rc<Keyring>,
    client: Rc<CryptoClient>,
    buffers: BufferPool,
}
impl PageCrypto {
    pub(crate) async fn sample_send(
        &self,
        ciphertext: CiphertextPage,
        scope: &RequestScope,
        sample: crate::telemetry::Work,
    ) {
        let envelope = ciphertext.envelope();
        let key = match self.keys.lease(
            Some(&envelope.page.version.object.cache),
            envelope.key_id,
            KeyPurpose::Page,
        ) {
            Ok(key) => key,
            Err(error) => {
                sample.finish(Some(error.into()));
                return;
            }
        };
        let _ = self
            .client
            .execute_sample(
                CryptoInput::VerifyTag { ciphertext },
                key,
                scope,
                Some(sample),
            )
            .await;
    }
    /// Verify ciphertext integrity with its AEAD tag, without decrypting, on
    /// the bounded crypto worker queue. Produces no plaintext.
    pub fn verify_tag<'a>(
        &'a self,
        ciphertext: CiphertextPage,
        scope: &'a RequestScope,
    ) -> Operation<'a, ()> {
        Box::pin(async move {
            let envelope = ciphertext.envelope();
            let key = self.keys.lease(
                Some(&envelope.page.version.object.cache),
                envelope.key_id,
                KeyPurpose::Page,
            )?;
            match self
                .client
                .execute(CryptoInput::VerifyTag { ciphertext }, key, scope)
                .await?
            {
                CryptoOutput::TagVerified(_) => Ok(()),
                _ => Err(Error::CorruptRecord),
            }
        })
    }
    /// I/O-local facade. Only owned page inputs and an immutable key lease cross
    /// to the engine; this Rc graph and its futures stay on I/O.
    ///
    /// Page ciphertext is sealed directly into `buffers`, this worker's
    /// aligned pool. The I/O thread checks the buffer out before submission,
    /// so a crypto thread shared by several workers always fills, and the
    /// page later returns, storage owned by the requesting worker.
    pub fn new(keys: Rc<Keyring>, client: Rc<CryptoClient>, buffers: BufferPool) -> Self {
        Self {
            keys,
            client,
            buffers,
        }
    }
    /// Derive the AES-256-GCM key and nonce that XAES-256-GCM uses for this
    /// page, so a GPU can authenticate and decrypt it. Checks the cache, key ID
    /// and purpose exactly as [`Self::decrypt`] does. The derived key is valid
    /// for this one page nonce and is wiped on drop. Three AES blocks, so it
    /// runs on the I/O thread rather than queueing on the crypto worker.
    pub(crate) fn derive_page_key(
        &self,
        envelope: &PageEnvelope,
    ) -> Result<racer_crypto::DerivedPageKey> {
        let cache = &envelope.page.version.object.cache;
        let key = self
            .keys
            .lease(Some(cache), envelope.key_id, KeyPurpose::Page)?;
        key.derive_page_subkey(cache, envelope.key_id, &envelope.nonce.0)
            .map_err(|_| Error::MissingKey)
    }
    /// Authenticate the entire page before constructing a publishable lease.
    /// Futures stay on I/O, even though inputs/completions are Send:
    /// ```compile_fail
    /// use racer::{security::PageCrypto,
    ///     memory::CiphertextPage,
    ///     admission::AdmissionPolicy, runtime::RequestScope};
    /// fn require_send<T: Send>(_: T) {}
    /// fn move_future(crypto: &PageCrypto, page: CiphertextPage,
    ///     output: racer::memory::PlaintextBuf, scope: &RequestScope) {
    ///     require_send(crypto.decrypt(page, output, scope));
    /// }
    /// ```
    pub fn decrypt<'a>(
        &'a self,
        ciphertext: CiphertextPage,
        plaintext: crate::memory::PlaintextBuf,
        scope: &'a RequestScope,
    ) -> Operation<'a, VerifiedPage> {
        Box::pin(async move {
            let envelope = ciphertext.envelope();
            let key = self.keys.lease(
                Some(&envelope.page.version.object.cache),
                envelope.key_id,
                KeyPurpose::Page,
            )?;
            match self
                .client
                .execute(
                    CryptoInput::Decrypt {
                        ciphertext,
                        plaintext,
                    },
                    key,
                    scope,
                )
                .await?
            {
                CryptoOutput::Decrypted(page, _original_ciphertext) => Ok(page),
                CryptoOutput::Encrypted(..)
                | CryptoOutput::TagVerified(_)
                | CryptoOutput::EnvelopeVerified(_)
                | CryptoOutput::DecryptedInto(_) => Err(Error::CorruptRecord),
            }
        })
    }
    /// Encrypt once; original ciphertext is reused verbatim for peers and disk.
    pub fn encrypt<'a>(
        &'a self,
        page: PageId,
        page_size: racer_wire::object::PageSize,
        plaintext: PlaintextBuffer,
        ciphertext: flow_control::Charge<AdmissionPolicy>,
        scope: &'a RequestScope,
    ) -> Operation<'a, (VerifiedPage, CiphertextPage)> {
        Box::pin(async move {
            let key = self
                .keys
                .active(&page.version.object.cache, KeyPurpose::Page)?;
            let ciphertext = {
                use racer_io::ring::IoBuffer;
                let length = plaintext
                    .bytes()?
                    .len()
                    .checked_add(TAG_LEN)
                    .ok_or(Error::InvalidRequest)?;
                Box::new(self.buffers.encryption_output(ciphertext, length)?)
            };
            match self
                .client
                .execute(
                    CryptoInput::Encrypt {
                        page,
                        page_size,
                        plaintext,
                        ciphertext,
                    },
                    key,
                    scope,
                )
                .await?
            {
                CryptoOutput::Encrypted(plaintext, ciphertext) => Ok((plaintext, ciphertext)),
                CryptoOutput::Decrypted(..)
                | CryptoOutput::TagVerified(_)
                | CryptoOutput::EnvelopeVerified(_)
                | CryptoOutput::DecryptedInto(_) => Err(Error::CorruptRecord),
            }
        })
    }
}

/// Constructed on a crypto helper thread, without access to the I/O service graph.
/// The vetted AEAD adapter processes owned jobs in bounded quanta, checks the
/// original deadline/cancellation, and returns every accepted job as a completion.
///
/// Helpers are identical workers of a [`CryptoShare`]: any helper takes, runs,
/// and completes a job from any lane of its share. A helper holds no lane, so
/// the number of helpers is independent of the number of I/O lanes. Completions
/// return through the source lane's port.
pub struct PageCryptoEngine {
    ctx: racer_io::WorkerCtx,

    share: Arc<CryptoShare>,

    /// Unique helper id within the share. Idle wakers are keyed by it.
    helper: usize,

    /// Next lane to try, so helpers spread over the share's lanes.
    cursor: usize,

    /// Last source lane this helper served, for the stolen-job metric.
    last_lane: Option<usize>,

    /// Next pick tries the foreign queue before the local lanes. Toggled after
    /// every taken job, so a helper whose local lanes never run empty still
    /// runs jobs forwarded from other nodes.
    foreign_first: bool,
}
type SharedPort = offload::WorkerPort<CryptoId, CryptoJob, CryptoCompletion>;
/// One lane's worker endpoint, reachable from every helper of its share group.
struct SharedLane {
    port: SharedPort,

    /// Jobs taken from this lane whose completions are not yet published.
    in_flight: usize,

    /// Completions a helper could not publish because the ring was full; any
    /// helper retries them. Undeliverable completions are dropped instead.
    deferred: std::collections::VecDeque<CryptoCompletion>,

    /// A helper observed closed submissions with no queued job.
    closed: bool,
}
/// A job a helper on another NUMA node handed to this share's helpers,
/// because its memory is on this node. Its completion goes back to `lane` of
/// `origin`, as for a job taken from another lane.
struct Forwarded {
    origin: Arc<CryptoShare>,

    lane: usize,

    job: CryptoJob,
}
/// Jobs forwarded to a share by helpers on other NUMA nodes.
#[derive(Default)]
struct ForeignQueue {
    jobs: std::collections::VecDeque<Forwarded>,

    /// Every helper of the share is gone; forwarding runs the job locally.
    closed: bool,
}
/// Whether one lane slot has queued, deferred, or closure-observation work.
/// An unrecorded closure counts as work: only `take` records it, so a helper
/// that skipped this slot while another helper held it must run another turn
/// to record the closure instead of parking on an empty, closed lane.
fn slot_backlog(slot: &Option<SharedLane>) -> bool {
    slot.as_ref().is_some_and(|shared| {
        shared.port.has_jobs()
            || !shared.deferred.is_empty()
            || (!shared.closed && shared.port.jobs_closed())
    })
}
/// Whether a failed completion publication can succeed on a later attempt.
/// A stale permit or a closed completion channel can never accept the
/// completion; only a momentarily full completions ring is worth retrying.
fn transient_publication(error: offload::Error) -> bool {
    matches!(error, offload::Error::Runtime(racer_io::Error::Overloaded))
}
/// Crypto lanes whose helpers may run each other's jobs, normally one NUMA node.
/// Every lock is held only for queue operations, never across AEAD work.
///
/// The share owns each lane's worker endpoint. Helpers are identical workers:
/// any helper may take, run, and complete a job from any lane in the share.
///
/// Shares of different nodes are linked with [`Self::link`]: a job that asks
/// for another node's helpers (a host-read decrypt into memory on that node)
/// is forwarded to that node's share, run by one of its helpers, and
/// completed on its origin lane.
pub struct CryptoShare {
    lanes: Box<[std::sync::Mutex<Option<SharedLane>>]>,

    /// Helpers that found no work anywhere, with the waker that drives them.
    idle: std::sync::Mutex<Vec<(usize, Waker)>>,

    /// Latest driver waker registered by each helper.
    drivers: std::sync::Mutex<Vec<(usize, Waker)>>,

    /// Helper engines attached to this share.
    helpers: std::sync::Mutex<std::collections::HashSet<usize>>,

    /// NUMA node of this share's helpers, when they are pinned to one.
    node: Option<usize>,

    /// Shares of other nodes that jobs may be forwarded to.
    peers: std::sync::OnceLock<Box<[std::sync::Weak<CryptoShare>]>>,

    /// Jobs forwarded here from other nodes' helpers.
    foreign: std::sync::Mutex<ForeignQueue>,

    /// One dispatcher per share, registered on every lane port. It wakes one
    /// helper instead of letting each helper overwrite the lane's single waker.
    dispatcher: std::sync::OnceLock<Waker>,

    /// A lane port consumed the registered dispatcher waker; rearm it before
    /// the next helper turn. This avoids re-registering on every poll.
    dispatch_stale: AtomicBool,
}
impl CryptoShare {
    /// Allocate a group of `lanes` slots, filled before helpers start.
    pub fn new(lanes: usize) -> Arc<Self> {
        Self::on_node(lanes, None)
    }
    /// [`Self::new`], for helpers pinned to NUMA node `node`.
    pub fn on_node(lanes: usize, node: Option<usize>) -> Arc<Self> {
        Arc::new(Self {
            lanes: (0..lanes).map(|_| std::sync::Mutex::new(None)).collect(),
            idle: std::sync::Mutex::new(Vec::new()),
            drivers: std::sync::Mutex::new(Vec::new()),
            helpers: std::sync::Mutex::new(std::collections::HashSet::new()),
            node,
            peers: std::sync::OnceLock::new(),
            foreign: std::sync::Mutex::new(ForeignQueue::default()),
            dispatcher: std::sync::OnceLock::new(),
            dispatch_stale: AtomicBool::new(false),
        })
    }
    /// Let jobs move between `shares` by node. Shares without a node, and
    /// shares already linked, are left alone.
    pub fn link(shares: &[Arc<Self>]) {
        for share in shares.iter().filter(|share| share.node.is_some()) {
            let peers = shares
                .iter()
                .filter(|peer| peer.node.is_some() && peer.node != share.node)
                .map(Arc::downgrade)
                .collect();
            let _ = share.peers.set(peers);
        }
    }
    /// Install one lane's worker endpoint. The share owns the endpoint until
    /// it is dropped after every lane and helper has fenced.
    pub(crate) fn install(self: &Arc<Self>, lane: usize, port: CryptoPort) {
        let dispatcher = self.dispatcher();
        port.queue.register_notification(&dispatcher);
        let mut slot = self.slot(lane);
        assert!(slot.is_none(), "crypto lane installed once");
        *slot = Some(SharedLane {
            port: port.queue,
            in_flight: 0,
            deferred: std::collections::VecDeque::new(),
            closed: false,
        });
    }
    /// The share-level dispatcher waker. It holds a weak share reference, so a
    /// lane port never keeps its share alive.
    fn dispatcher(self: &Arc<Self>) -> Waker {
        self.dispatcher
            .get_or_init(|| Waker::from(Arc::new(ShareWake(Arc::downgrade(self)))))
            .clone()
    }
    /// Re-register the dispatcher after a lane port consumed it.
    fn rearm_dispatchers(&self) {
        if !self.dispatch_stale.swap(false, Ordering::AcqRel) {
            return;
        }
        let Some(waker) = self.dispatcher.get().cloned() else {
            return;
        };
        for lane in 0..self.lanes.len() {
            let mut slot = self.slot(lane);
            if let Some(shared) = slot.as_mut() {
                shared.port.register_notification(&waker);
            }
        }
    }
    /// Attach one helper engine. Idle keys are per share, so ids are unique.
    fn attach_helper(&self, helper: usize) {
        let inserted = self
            .helpers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(helper);
        assert!(inserted, "crypto helper attached twice");
    }
    /// Detach one helper engine; true when it was the share's last helper.
    fn detach_helper(&self, helper: usize) -> bool {
        let mut helpers = self
            .helpers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        helpers.remove(&helper);
        helpers.is_empty()
    }
    fn foreign(&self) -> std::sync::MutexGuard<'_, ForeignQueue> {
        self.foreign
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    /// Whether any helper engine is attached. Forwarding takes `foreign`
    /// before this lock; nothing takes them in the opposite order.
    fn has_helpers(&self) -> bool {
        !self
            .helpers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    }
    /// The linked share of node `node`, when it is not this share's node.
    fn peer_on(&self, node: u16) -> Option<Arc<Self>> {
        let node = Some(usize::from(node));
        if self.node.is_none() || self.node == node {
            return None;
        }
        self.peers
            .get()?
            .iter()
            .filter_map(std::sync::Weak::upgrade)
            .find(|peer| peer.node == node)
    }
    /// Hand `job`, taken from `lane` of this share, to the helpers of the
    /// node it asks for. Returns the job, to run here, when it asks for no
    /// other linked node, or when that node has no helper attached to run it.
    /// The last helper drains queued jobs as it detaches.
    fn forward(self: &Arc<Self>, lane: usize, mut job: CryptoJob) -> Option<CryptoJob> {
        let Some(peer) = job
            .permit
            .measurement
            .node
            .and_then(|node| self.peer_on(node))
        else {
            return Some(job);
        };
        {
            let mut foreign = peer.foreign();
            // Lock order is `foreign` then `helpers`. The last helper empties
            // `helpers` and releases that lock before `close_foreign` takes
            // `foreign`, so a job is queued only while a helper exists to run
            // it or to drain it on detach. Without this check a peer whose
            // helper failed to start would retain the job and its origin lane
            // would wait forever.
            if foreign.closed || !peer.has_helpers() {
                return Some(job);
            }
            job.permit.measurement.forwarded = true;
            foreign.jobs.push_back(Forwarded {
                origin: self.clone(),
                lane,
                job,
            });
        }
        peer.wake_idle(None);
        None
    }
    fn take_foreign(&self) -> Option<Forwarded> {
        self.foreign().jobs.pop_front()
    }
    /// After this share's last helper is gone, refuse further forwarding and
    /// return the jobs still queued, for the caller to run.
    fn close_foreign(&self) -> Vec<Forwarded> {
        let mut foreign = self.foreign();
        foreign.closed = true;
        foreign.jobs.drain(..).collect()
    }
    fn slot(&self, lane: usize) -> std::sync::MutexGuard<'_, Option<SharedLane>> {
        // Holders never panic while mutating; recover the data on poison.
        self.lanes[lane]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    fn idle(&self) -> std::sync::MutexGuard<'_, Vec<(usize, Waker)>> {
        self.idle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    fn drivers(&self) -> std::sync::MutexGuard<'_, Vec<(usize, Waker)>> {
        self.drivers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    /// Record the helper's latest driver waker. The dispatcher falls back to
    /// one of these when no helper has advertised idleness yet.
    fn register_driver(&self, helper: usize, waker: &Waker) {
        let mut drivers = self.drivers();
        match drivers.iter_mut().find(|(id, _)| *id == helper) {
            Some((_, current)) => current.clone_from(waker),
            None => drivers.push((helper, waker.clone())),
        }
    }
    fn remove_driver(&self, helper: usize) {
        self.drivers().retain(|(id, _)| *id != helper);
    }
    /// Wake one idle helper to help with backlog. Prefer the most recently
    /// idle helper, keeping sparse demand on a smaller hot set. Wake its
    /// registered driver as well as the waker of its last poll when they
    /// differ, so a diagnostic or noop poll cannot hide the helper. A
    /// dispatcher wake (no `except`) may instead wake a registered driver
    /// when no helper has advertised idleness yet; synthetic backlog
    /// expansion never does.
    fn wake_idle(&self, except: Option<usize>) {
        let idle = {
            let mut idle = self.idle();
            idle.iter()
                .rposition(|(idle, _)| Some(*idle) != except)
                .map(|index| idle.swap_remove(index))
        };
        if let Some((helper, waiter)) = idle {
            // Clone the registered driver out before waking anything: never
            // hold `idle` and `drivers` together, and never wake under a lock.
            let driver = {
                let drivers = self.drivers();
                drivers
                    .iter()
                    .find(|(idle, _)| *idle == helper)
                    .map(|(_, waker)| waker.clone())
            };
            match driver {
                Some(driver) => {
                    driver.wake_by_ref();
                    if !driver.will_wake(&waiter) {
                        waiter.wake();
                    }
                }
                None => waiter.wake(),
            }
            return;
        }
        if except.is_none() {
            let driver = {
                let drivers = self.drivers();
                drivers
                    .iter()
                    .rposition(|(idle, _)| Some(*idle) != except)
                    .map(|index| drivers[index].1.clone())
            };
            if let Some(waker) = driver {
                waker.wake();
            }
        }
    }
    /// Wake every idle helper to recheck a drain transition. Draining is
    /// share-wide, so any parked helper may be the one that must publish the
    /// share's final drain; waking one would leave the rest parked. Wake each
    /// helper's registered driver as well as the waker of its last poll when
    /// they differ, so a diagnostic or noop poll cannot hide the helper. When
    /// no helper is idle, fall back to every registered driver, as
    /// [`Self::wake_idle`] falls back to one.
    fn wake_all_idle(&self) {
        let idle = {
            let mut idle = self.idle();
            idle.drain(..).collect::<Vec<(usize, Waker)>>()
        };
        if idle.is_empty() {
            let drivers = {
                let drivers = self.drivers();
                drivers
                    .iter()
                    .map(|(_, waker)| waker.clone())
                    .collect::<Vec<Waker>>()
            };
            for waker in drivers {
                waker.wake();
            }
            return;
        }
        for (helper, waiter) in idle {
            // Clone the registered driver out before waking anything: never
            // hold `idle` and `drivers` together, and never wake under a lock.
            let driver = {
                let drivers = self.drivers();
                drivers
                    .iter()
                    .find(|(idle, _)| *idle == helper)
                    .map(|(_, waker)| waker.clone())
            };
            match driver {
                Some(driver) => {
                    driver.wake_by_ref();
                    if !driver.will_wake(&waiter) {
                        waiter.wake();
                    }
                }
                None => waiter.wake(),
            }
        }
    }
    fn set_idle(&self, helper: usize, waker: &Waker) {
        let mut idle = self.idle();
        match idle.iter_mut().find(|(idle, _)| *idle == helper) {
            Some((_, current)) => current.clone_from(waker),
            None => idle.push((helper, waker.clone())),
        }
    }
    fn clear_idle(&self, helper: usize) {
        self.idle().retain(|(idle, _)| *idle != helper);
    }
    /// Whether any lane or the foreign queue has queued, deferred, or
    /// not-yet-recorded closure work. A lane whose client stopped submitting
    /// and whose queue is empty is backlog until a helper runs `take` and
    /// records the closure: the helper that skipped the lane while another
    /// helper held its slot must retry, or it could park after the other helper
    /// finishes the lane's last job and never wake the share's drain.
    /// A contended lane is also possible backlog: the lock is only held for
    /// queue operations, and skipping the lane here could park the last helper
    /// while its queue still holds work.
    fn has_backlog(&self) -> bool {
        if self
            .foreign
            .try_lock()
            .map_or(true, |foreign| !foreign.jobs.is_empty())
        {
            return true;
        }
        (0..self.lanes.len()).any(|lane| match self.lanes[lane].try_lock() {
            Ok(slot) => slot_backlog(&slot),
            // Recover the data a panic left behind, as every blocking lock does.
            Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                slot_backlog(&poisoned.into_inner())
            }
            Err(std::sync::TryLockError::WouldBlock) => true,
        })
    }
    /// Retry deferred completions on every lane. Any helper may publish them.
    /// A transient failure stays deferred for the next attempt; a completion
    /// that can never be delivered is dropped, releasing its permit, so one
    /// closed lane cannot stop this helper from retrying the other lanes.
    fn retry_deferred(&self) {
        let mut wake = false;
        for lane in 0..self.lanes.len() {
            let mut slot = self.slot(lane);
            let Some(shared) = slot.as_mut() else {
                continue;
            };
            let mut settled = false;
            while let Some(completion) = shared.deferred.pop_front() {
                match shared.port.complete(completion) {
                    Ok(()) => settled = true,
                    Err(failure) if transient_publication(failure.error) => {
                        shared.deferred.push_front(failure.command);
                        break;
                    }
                    Err(_) => settled = true,
                }
            }
            if settled && shared.closed && shared.in_flight == 0 && shared.deferred.is_empty() {
                wake = true;
            }
        }
        if wake {
            // A closed lane settled; every helper waiting to drain may be idle.
            self.wake_all_idle();
        }
    }
    /// Take one queued job from any lane, round-robin from `cursor`. Closure is
    /// recorded here: a helper that observes closed submissions and an empty
    /// queue marks the lane closed while holding its slot.
    fn take(&self, cursor: &mut usize) -> Result<Option<(usize, CryptoJob)>> {
        let count = self.lanes.len();
        let mut closed_any = false;
        for step in 0..count {
            let lane = (*cursor + step) % count;
            let mut slot = match self.lanes[lane].try_lock() {
                Ok(slot) => slot,
                // Another helper holds this lane briefly; try it next turn.
                Err(std::sync::TryLockError::WouldBlock) => continue,
                // A panic under the lock must not strand this lane's queue.
                Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            };
            let Some(shared) = slot.as_mut() else {
                continue;
            };
            let mut closed = false;
            let job = match shared.port.try_job()? {
                Some(job) => Some(job),
                None => {
                    // Acquiring close observes the final publication, so the
                    // empty check must follow it before recording closure.
                    if !shared.closed && shared.port.jobs_closed() {
                        match shared.port.try_job()? {
                            Some(job) => Some(job),
                            None => {
                                shared.closed = true;
                                closed = true;
                                None
                            }
                        }
                    } else {
                        None
                    }
                }
            };
            if let Some(job) = job {
                shared.in_flight += 1;
                *cursor = (lane + 1) % count;
                drop(slot);
                if closed {
                    // Every helper waiting to drain must recheck a closure,
                    // even when another lane still has a job for this helper.
                    self.wake_all_idle();
                }
                return Ok(Some((lane, job)));
            }
            closed_any |= closed;
        }
        if closed_any {
            // This may be the share's final lane closure; wake every drain.
            self.wake_all_idle();
        }
        Ok(None)
    }
    /// Publish a job's completion on its source lane. A transient publication
    /// failure is deferred for any helper to retry; a completion that can never
    /// be delivered, like an absent slot, is dropped and releases its permit.
    fn finish(&self, source: usize, completion: CryptoCompletion) {
        let (drained, deferred) = {
            let mut slot = self.slot(source);
            match slot.as_mut() {
                Some(shared) => {
                    shared.in_flight -= 1;
                    if let Err(failure) = shared.port.complete(completion)
                        && transient_publication(failure.error)
                    {
                        shared.deferred.push_back(failure.command);
                    }
                    (
                        shared.closed && shared.in_flight == 0 && shared.deferred.is_empty(),
                        !shared.deferred.is_empty(),
                    )
                }
                None => (false, false),
            }
        };
        if drained {
            // A closed lane settled; every helper waiting to drain may be idle.
            self.wake_all_idle();
        } else if deferred {
            // Deferred completions are ordinary backlog for any one helper.
            self.wake_idle(None);
        }
    }
    /// All lanes closed, with no job running or awaiting publication.
    fn is_drained(&self) -> bool {
        (0..self.lanes.len()).all(|lane| {
            self.slot(lane).as_ref().is_none_or(|shared| {
                shared.closed && shared.in_flight == 0 && shared.deferred.is_empty()
            })
        })
    }
}
/// Wakes one idle helper when any lane port publishes work or closure.
struct ShareWake(std::sync::Weak<CryptoShare>);
impl std::task::Wake for ShareWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        if let Some(share) = self.0.upgrade() {
            share.dispatch_stale.store(true, Ordering::Release);
            share.wake_idle(None);
        }
    }
}
impl PageCryptoEngine {
    /// Construct a helper of `runtime`'s share. A standalone runtime with one
    /// lane port builds a one-slot share, so tests and DST need no share setup.
    pub fn new(runtime: CryptoRuntime) -> Self {
        let CryptoRuntime { port, share, ctx } = runtime;
        let (share, helper) = match (port, share) {
            (Some(port), None) => {
                let share = CryptoShare::new(1);
                share.install(0, port);
                share.attach_helper(0);
                (share, 0)
            }
            (None, Some((share, helper))) => {
                share.attach_helper(helper);
                (share, helper)
            }
            _ => panic!("crypto runtime needs exactly one lane port or one shared helper"),
        };
        Self {
            ctx,
            share,
            helper,
            cursor: 0,
            last_lane: None,
            foreign_first: false,
        }
    }
    /// The crypto thread's clock and entropy.
    pub fn ctx(&self) -> &racer_io::WorkerCtx {
        &self.ctx
    }
    /// All fallible work borrows input. Ownership transfers only after the final
    /// cancellation check, so failures retain the exact input and quota owners.
    pub fn process(job: CryptoJob, ctx: &racer_io::WorkerCtx) -> CryptoCompletion {
        let measurement_start = ctx.clock.now();
        let CryptoJob {
            mut permit,
            input,
            key,
            scope,
        } = job;
        let input = match input {
            CryptoInput::VerifyEnvelope(job) => {
                let outcome = job.verify(&scope);
                permit.executed(ctx.clock.now(), measurement_start);
                return CryptoCompletion {
                    permit,
                    outcome,
                    _key: key,
                };
            }
            CryptoInput::DecryptInto(mut job) => {
                let outcome = match scope.check().and_then(|()| job.run()) {
                    Ok(()) => CryptoOutcome::Completed(CryptoOutput::DecryptedInto(job)),
                    Err(error) => {
                        if error == Error::CorruptRecord {
                            permit.rejected(IntegrityRejection::Aead);
                        }
                        permit.measurement.failure = Some(DecryptFailureMeta {
                            request: scope.request,
                            engine_ms: crate::telemetry::unix_millis(ctx.clock.wall_now()),
                        });
                        CryptoOutcome::Failed {
                            input: CryptoInput::DecryptInto(job),
                            error,
                        }
                    }
                };
                permit.executed(ctx.clock.now(), measurement_start);
                return CryptoCompletion {
                    permit,
                    outcome,
                    _key: key,
                };
            }
            input => input,
        };
        let mut input = input;
        let prepared = Self::prepare(
            &mut input,
            key.as_ref().expect("page job key"),
            &scope,
            &mut permit,
            ctx,
        );
        if let Some(sample) = &mut permit.send_sample
            && let CryptoInput::VerifyTag { ciphertext } = &input
            && let Ok(aad) = page_aad(ciphertext.envelope())
        {
            sample.facts = Some(capture_aead_failure(
                ciphertext,
                &aad,
                scope.request,
                crate::telemetry::unix_millis(ctx.clock.wall_now()),
            ));
        }
        let outcome = match prepared {
            Err(error) => {
                if permit.measurement.decrypt {
                    permit.measurement.failure = Some(DecryptFailureMeta {
                        request: scope.request,
                        engine_ms: crate::telemetry::unix_millis(ctx.clock.wall_now()),
                    });
                }
                CryptoOutcome::Failed { input, error }
            }
            Ok(envelope) => Self::complete(input, envelope),
        };
        permit.executed(ctx.clock.now(), measurement_start);
        CryptoCompletion {
            permit,
            outcome,
            _key: key,
        }
    }

    /// Borrow every quota owner until crypto and the final cancellation check succeed.
    fn prepare(
        input: &mut CryptoInput,
        key: &racer_crypto::identity::KeyLease,
        scope: &RequestScope,
        permit: &mut CryptoPermit,
        ctx: &racer_io::WorkerCtx,
    ) -> Result<PageEnvelope> {
        scope.check().inspect_err(|error| {
            permit.measurement.scope_failure = crate::telemetry::DecryptScopeFailure::Entry(*error);
        })?;
        if let CryptoInput::VerifyTag { ciphertext } = input {
            verify_stored_tag(key, ciphertext)?;
            scope.check()?;
            return Ok(ciphertext.envelope().clone());
        }
        key.require_purpose(KeyPurpose::Page)?;
        let envelope = match input {
            CryptoInput::VerifyEnvelope(_) => unreachable!("envelope handled above"),
            CryptoInput::DecryptInto(_) => unreachable!("decrypt-into handled above"),
            CryptoInput::VerifyTag { .. } => unreachable!("tag check handled above"),
            CryptoInput::Encrypt {
                page,
                page_size,
                plaintext,
                ciphertext,
            } => {
                if key.cache() != &page.version.object.cache {
                    return Err(Error::MissingKey);
                }
                let raw = plaintext.bytes()?;
                plaintext
                    .reservation()
                    .validate(ResourceClass::Plaintext, raw.len())?;
                if plaintext.reservation().key() != Some(&page.version.object.cache) {
                    return Err(Error::InvalidConfiguration);
                }
                let length = u32::try_from(raw.len()).map_err(|_| Error::InvalidRequest)?;
                let envelope = PageEnvelope {
                    cipher: crate::model::PageCipher::Xaes256Gcm,
                    page_size: *page_size,
                    page: page.clone(),
                    key_id: key.id(),
                    nonce: fresh_nonce(&ctx.rng)?,
                    plaintext_length: length,
                    ciphertext_length: length.checked_add(16).ok_or(Error::InvalidRequest)?,
                };
                PageAad::new(&envelope)?;
                let charge = ciphertext.charge();
                charge.validate(ResourceClass::Ciphertext, ciphertext.capacity())?;
                if charge.key() != Some(&page.version.object.cache) {
                    return Err(Error::InvalidConfiguration);
                }
                let cache = &page.version.object.cache;
                if ciphertext.len() != envelope.ciphertext_length as usize {
                    return Err(Error::InvalidConfiguration);
                }
                let output = ciphertext.as_mut_slice();
                // Plaintext input remains immutable until the final cancellation
                // check. AEAD output is erased if sealing fails part way, since
                // pooled ciphertext storage is recycled without a wipe.
                if let Err(error) = with_page_aad(&envelope, |aad| {
                    key.seal_page(cache, &envelope.nonce.0, aad, raw, &mut *output)
                })? {
                    output.fill(0);
                    return Err(error.into());
                }
                envelope
            }
            CryptoInput::Decrypt {
                ciphertext,
                plaintext,
            } => {
                let envelope = ciphertext.envelope();
                {
                    if key.cache() != &envelope.page.version.object.cache
                        || key.id() != envelope.key_id
                    {
                        return Err(Error::MissingKey);
                    }
                    PageAad::new(envelope)?;
                    let length = envelope.plaintext_length as usize;
                    if ciphertext.bytes().len() != envelope.ciphertext_length as usize
                        || length.checked_add(TAG_LEN) != Some(ciphertext.bytes().len())
                    {
                        return Err(Error::CorruptRecord);
                    }
                    let charge = plaintext.charge();
                    if plaintext.len() != length
                        || charge
                            .validate(ResourceClass::Plaintext, plaintext.capacity())
                            .is_err()
                    {
                        return Err(Error::InvalidConfiguration);
                    }
                    if charge.key() != Some(&envelope.page.version.object.cache) {
                        return Err(Error::InvalidConfiguration);
                    }
                    with_page_aad(envelope, |aad| {
                        key.open_page(
                            &envelope.page.version.object.cache,
                            envelope.key_id,
                            &envelope.nonce.0,
                            aad,
                            ciphertext.bytes(),
                            &mut plaintext[..],
                        )
                        .map_err(|_| aad.to_vec())
                    })?
                    .map_err(|aad| {
                        // Erase partial output now; the storage outlives the
                        // failure with the returned input.
                        plaintext.fill(0);
                        permit.rejected(IntegrityRejection::Aead);
                        permit.aead_failure = Some(capture_aead_failure(
                            ciphertext,
                            &aad,
                            scope.request,
                            crate::telemetry::unix_millis(ctx.clock.wall_now()),
                        ));
                        Error::CorruptRecord
                    })?;
                    envelope.clone()
                }
            }
        };
        scope.check().inspect_err(|error| {
            permit.measurement.scope_failure = crate::telemetry::DecryptScopeFailure::Final(*error);
        })?;
        Ok(envelope)
    }

    /// Infallible ownership transfer after preparation; failures never consume input.
    fn complete(input: CryptoInput, envelope: PageEnvelope) -> CryptoOutcome {
        match input {
            CryptoInput::VerifyEnvelope(_) => unreachable!("envelope handled above"),
            CryptoInput::DecryptInto(_) => unreachable!("decrypt-into handled above"),
            CryptoInput::VerifyTag { ciphertext } => {
                CryptoOutcome::Completed(CryptoOutput::TagVerified(ciphertext))
            }
            CryptoInput::Encrypt {
                page,
                plaintext,
                ciphertext,
                ..
            } => {
                let plain = VerifiedPage {
                    inner: Arc::new(VerifiedBytes {
                        page,
                        storage: plaintext.into_buf(),
                    }),
                };
                let encrypted = CiphertextPage::from_aligned(*ciphertext, envelope);
                CryptoOutcome::Completed(CryptoOutput::Encrypted(plain, encrypted))
            }
            CryptoInput::Decrypt {
                ciphertext,
                plaintext,
            } => {
                let page = VerifiedPage {
                    inner: Arc::new(VerifiedBytes {
                        page: envelope.page,
                        storage: plaintext,
                    }),
                };
                CryptoOutcome::Completed(CryptoOutput::Decrypted(page, ciphertext))
            }
        }
    }
    fn drive(&mut self, cx: &mut Context<'_>, budget: usize) -> Result<()> {
        // A lane port consumed the one dispatcher waker; arm every lane again
        // before this helper can park. This happens only after a wake event.
        self.share.rearm_dispatchers();
        // Publish completions a helper could not, before taking more work.
        self.share.retry_deferred();
        let mut processed = 0;
        while processed < budget {
            // Alternate which source is tried first. A helper whose local lanes
            // never run empty would otherwise never reach the foreign queue,
            // retaining forwarded jobs and their permits indefinitely.
            if self.foreign_first
                && let Some(forwarded) = self.share.take_foreign()
            {
                self.foreign_first = !self.foreign_first;
                self.run_forwarded(forwarded);
                processed += 1;
                continue;
            }
            let Some((source, job)) = self.share.take(&mut self.cursor)? else {
                match self.share.take_foreign() {
                    Some(forwarded) => {
                        self.foreign_first = !self.foreign_first;
                        self.run_forwarded(forwarded);
                        processed += 1;
                        continue;
                    }
                    None => break,
                }
            };
            self.foreign_first = !self.foreign_first;
            // A job for memory on another node runs on that node's helpers.
            let Some(mut job) = self.share.forward(source, job) else {
                processed += 1;
                continue;
            };
            job.permit.dequeued(self.ctx.clock.now());
            job.permit.measurement.stolen = self.last_lane.is_some_and(|last| last != source);
            self.last_lane = Some(source);
            // Wake an idle sibling before running this page, so the queued
            // pages of a batch run on different crypto CPUs. Submissions that
            // arrive during processing wake helpers through the lane
            // dispatcher.
            if self.share.has_backlog() {
                self.share.wake_idle(Some(self.helper));
            }
            let completion = Self::process(job, &self.ctx);
            processed += 1;
            self.share.finish(source, completion);
        }
        if budget != 0 && processed == budget {
            self.share.clear_idle(self.helper);
            cx.waker().wake_by_ref();
        } else if budget != 0 {
            // Advertise idleness, then recheck so a backlog published in
            // between is not missed.
            self.share.set_idle(self.helper, cx.waker());
            if self.share.has_backlog() {
                self.share.clear_idle(self.helper);
                cx.waker().wake_by_ref();
            }
        }
        Ok(())
    }
    /// Run a job forwarded from another node and complete it on its origin.
    fn run_forwarded(&self, forwarded: Forwarded) {
        let Forwarded {
            origin,
            lane,
            mut job,
        } = forwarded;
        job.permit.dequeued(self.ctx.clock.now());
        let completion = Self::process(job, &self.ctx);
        origin.finish(lane, completion);
    }
    /// Every lane in the share is closed with no job running or deferred.
    fn is_drained(&self) -> bool {
        self.share.is_drained()
    }
}
impl Drop for PageCryptoEngine {
    /// Detach this helper; retain every lane endpoint until the share is dropped.
    fn drop(&mut self) {
        self.share.clear_idle(self.helper);
        self.share.remove_driver(self.helper);
        // The last helper of the share runs jobs forwarded to it, so their
        // origin lanes still see every completion.
        if self.share.detach_helper(self.helper) {
            for forwarded in self.share.close_foreign() {
                self.run_forwarded(forwarded);
            }
        }
    }
}
impl crate::lifecycle::Service<RequestScope> for PageCryptoEngine {
    fn register_driver(&self, waker: &std::task::Waker) {
        self.share.register_driver(self.helper, waker);
    }
    fn start<'a>(&'a mut self, scope: &'a RequestScope) -> Operation<'a, ()> {
        Box::pin(async move { scope.check() })
    }
    fn poll_budgeted(&mut self, cx: &mut Context<'_>, work_budget: usize) -> Result<()> {
        // A helper error ends the worker group; name it before the process exits.
        self.drive(cx, work_budget).inspect_err(|error| {
            if *error != Error::Canceled {
                eprintln!("racer: stage=crypto-helper fatal error={error:?}");
            }
        })
    }
    fn drain<'a>(&'a mut self, scope: &'a RequestScope) -> Operation<'a, ()> {
        Box::pin(futures::future::poll_fn(move |cx| {
            // Deadline never drops accepted owners; canceled jobs become failures.
            // Match the shared executor's one-page turn during teardown too.
            if let Err(error) = self.drive(cx, 1) {
                return Poll::Ready(Err(error));
            }
            if self.is_drained() {
                Poll::Ready(Ok(()))
            } else {
                let _ = scope;
                Poll::Pending
            }
        }))
    }
    fn shutdown<'a>(&'a mut self, scope: &'a RequestScope) -> Operation<'a, ()> {
        self.drain(scope)
    }
}
/// Decrypted context remains charged for the complete local origin operation.
pub struct ChargedOriginContext {
    context: OriginContext,
    _reservation: flow_control::Charge<AdmissionPolicy>,
}
impl Deref for ChargedOriginContext {
    type Target = OriginContext;
    fn deref(&self) -> &OriginContext {
        &self.context
    }
}

fn credential_aad(
    key: KeyId,
    object: &ObjectId,
    request: RequestId,
    attempt: AttemptId,
    metadata: Option<&[u8]>,
) -> Result<Zeroizing<Vec<u8>>> {
    // Allocate once so reallocations cannot leave metadata in an unwiped buffer.
    let capacity = 128usize
        .checked_add(object.cache.0.len())
        .and_then(|n| n.checked_add(metadata.map_or(0, <[u8]>::len)))
        .ok_or(Error::InvalidRequest)?;
    let mut out = Zeroizing::new(Vec::with_capacity(capacity));
    out.extend_from_slice(b"racer/credentials/aead/v1\0");
    out.extend_from_slice(&key.0);
    field(&mut out, object.cache.0.as_bytes())?;
    out.extend_from_slice(&object.key.0);
    out.extend_from_slice(&request.0);
    out.extend_from_slice(&attempt.0);
    out.push(u8::from(metadata.is_some()));
    if let Some(metadata) = metadata {
        field(&mut out, metadata)?;
    }
    Ok(out)
}
fn credential_bounds(
    object: &ObjectId,
    metadata: Option<&[u8]>,
    credential_length: usize,
) -> Result<usize> {
    if !racer_crypto::identity::canonical_uuid(&object.cache.0)
        || metadata.is_some_and(|m| m.len() > crate::model::MAX_FIELD_BYTES)
        || credential_length > crate::model::MAX_FIELD_BYTES + 16
    {
        return Err(Error::InvalidRequest);
    }
    512usize
        .checked_add(object.cache.0.len())
        .and_then(|n| n.checked_add(metadata.map_or(0, <[u8]>::len)))
        .and_then(|n| n.checked_add(credential_length))
        .ok_or(Error::InvalidRequest)
}
/// Ephemeral credential AEAD, separate from immutable page encryption and storage.
/// Domain-separate keys/AAD from pages. Bind cache/key, request/attempt, and opaque
/// metadata. Relays keep this envelope opaque; eligible origin fetchers may open it.
/// No credential fingerprint or credential value becomes a cache/singleflight key.
/// One request owner lends its raw context to each seal; independently owned
/// envelopes can coexist and leave that borrow's lifetime. Nonces are generated
/// internally and temporary secrets are zeroized.
/// ```no_run
/// use racer::{error::Result, model::AttemptId,
///     runtime::RequestScope, security::{CredentialCrypto, OriginContext, PeerOriginContext}};
/// fn fanout(crypto: &CredentialCrypto, origin: &OriginContext, scope: &RequestScope,
///     first: AttemptId, second: AttemptId) -> Result<(PeerOriginContext, PeerOriginContext)> {
///     let a = crypto.seal(origin, first, scope)?;
///     let b = crypto.seal(origin, second, scope)?;
///     Ok((a, b))
/// }
/// fn retry_after_failure(crypto: &CredentialCrypto, origin: &OriginContext,
///     scope: &RequestScope, first: AttemptId, retry: AttemptId) -> Result<PeerOriginContext> {
///     match crypto.seal(origin, first, scope) {
///         Ok(envelope) => Ok(envelope),
///         Err(_) => crypto.seal(origin, retry, scope),
///     }
/// }
/// ```
pub struct CredentialCrypto {
    keys: Rc<Keyring>,
    admission: Rc<flow_control::Quotas<AdmissionPolicy>>,
    /// Credential nonces: [`racer_io::Rng::os`] outside simulation.
    rng: racer_io::Rng,
}
impl CredentialCrypto {
    /// Independently charged zeroizing context. Warm admission may transfer this
    /// owner to a bounded job with its own scope after the HEAD response ends.
    pub(crate) fn local_context(
        &self,
        context: &OriginContext,
        scope: &RequestScope,
    ) -> Result<ChargedOriginContext> {
        scope.check()?;
        let metadata = context.metadata.as_ref().map(OpaqueMetadata::as_header);
        let raw = context
            .authorization
            .as_ref()
            .map(Authorization::expose_for_origin);
        let size = credential_bounds(&context.object, metadata, raw.map_or(0, <[u8]>::len))?;
        let reservation = self.admission.reserve(
            Some(&context.object.cache),
            ResourceClass::RequestContext,
            size,
        )?;
        let context = OriginContext {
            object: context.object.clone(),
            metadata: metadata.map(OpaqueMetadata::from_header).transpose()?,
            authorization: raw.map(Authorization::from_header).transpose()?,
        };
        scope.check()?;
        Ok(ChargedOriginContext {
            context,
            _reservation: reservation,
        })
    }
    pub fn new(
        keys: Rc<Keyring>,
        admission: Rc<flow_control::Quotas<AdmissionPolicy>>,
        rng: racer_io::Rng,
    ) -> Self {
        Self {
            keys,
            admission,
            rng,
        }
    }
    /// Borrow only for this bounded synchronous call; never retain, clone, enqueue,
    /// or cache the raw context. Each retry/fanout uses a new attempt ID and calls
    /// seal again, even when the credential bytes are identical. The output owns
    /// its object/metadata copies and encrypted bytes, independent of this borrow.
    ///
    /// Before allocation, check the original scope and all field/encoded lengths
    /// (including overflow, tag, and AAD scratch), then reserve RequestContext bytes
    /// against context.object.cache. Retain output quota in PeerOriginContext;
    /// temporary quota ends only when sealing stops accessing its scratch. Reject
    /// saturation rather than allocating uncharged bytes. Copy opaque metadata
    /// exactly, preserving absent versus present-empty; never normalize headers.
    ///
    /// Select KeyPurpose::OriginCredentials, never a page key. For every encryption
    /// generate a fresh CSPRNG 192-bit nonce internally, independent of attempt IDs,
    /// page nonces, and connection challenges. Canonical, versioned credential-domain
    /// AAD binds key ID, object (cache UID + exact key), scope.request, attempt, and
    /// opaque metadata presence/length/bytes. Encrypt the exact Authorization bytes.
    /// A missing Authorization still requires an owned, charged peer context and
    /// signed metadata; it must not bypass scope checks or admission.
    ///
    /// Recheck cancellation/deadline before returning; errors release local work
    /// without consuming origin. No detached work can outlive this borrow. The
    /// envelope retains the original scope for transport, which must retain quota
    /// through any submitted I/O completion even if its waiting future is dropped.
    /// Output and temporary scratch have independent admission charges.
    pub fn seal(
        &self,
        context: &OriginContext,
        attempt: AttemptId,
        scope: &RequestScope,
    ) -> Result<PeerOriginContext> {
        scope.check()?;
        let metadata = context.metadata.as_ref().map(OpaqueMetadata::as_header);
        let raw = context
            .authorization
            .as_ref()
            .map(Authorization::expose_for_origin);
        let size = credential_bounds(&context.object, metadata, raw.map_or(0, <[u8]>::len) + 16)?;
        let reservation = self.admission.reserve(
            Some(&context.object.cache),
            ResourceClass::RequestContext,
            size,
        )?;
        let _scratch = self.admission.reserve(
            Some(&context.object.cache),
            ResourceClass::RequestContext,
            size,
        )?;
        let authorization = if let Some(raw) = raw {
            let key = self
                .keys
                .active(&context.object.cache, KeyPurpose::OriginCredentials)?;
            let nonce = fresh_nonce(&self.rng)?;
            let aad = credential_aad(key.id(), &context.object, scope.request, attempt, metadata)?;
            let mut bytes = Zeroizing::new(vec![0; raw.len() + TAG_LEN]);
            key.seal_credentials(&context.object.cache, &nonce.0, &aad, raw, &mut bytes)
                .map_err(Error::from)?;
            Some(EncryptedAuthorization {
                key_id: key.id(),
                nonce,
                ciphertext: std::mem::take(&mut *bytes),
            })
        } else {
            None
        };
        let metadata = metadata.map(OpaqueMetadata::from_header).transpose()?;
        scope.check()?;
        Ok(PeerOriginContext {
            object: context.object.clone(),
            request: scope.request,
            attempt,
            metadata,
            authorization,
            reservation,
            scope: scope.clone(),
        })
    }
    pub fn open_charged(
        &self,
        context: PeerOriginContext,
        request: RequestId,
        attempt: AttemptId,
    ) -> Result<ChargedOriginContext> {
        context.scope.check()?;
        if context.request != request
            || context.attempt != attempt
            || context.scope.request != request
        {
            return Err(Error::Unauthorized);
        }
        let metadata = context.metadata.as_ref().map(OpaqueMetadata::as_header);
        let size = credential_bounds(
            &context.object,
            metadata,
            context
                .authorization
                .as_ref()
                .map_or(0, |a| a.ciphertext.len()),
        )?;
        context
            .reservation
            .validate(ResourceClass::RequestContext, size)?;
        if context.reservation.key() != Some(&context.object.cache) {
            return Err(Error::Unauthorized);
        }
        let output = self.admission.reserve(
            Some(&context.object.cache),
            ResourceClass::RequestContext,
            size,
        )?;
        let _scratch = self.admission.reserve(
            Some(&context.object.cache),
            ResourceClass::RequestContext,
            size.checked_mul(2).ok_or(Error::InvalidRequest)?,
        )?;
        let authorization = if let Some(encrypted) = &context.authorization {
            if encrypted.ciphertext.len() < 16 {
                return Err(Error::Unauthorized);
            }
            let key = self.keys.lease(
                Some(&context.object.cache),
                encrypted.key_id,
                KeyPurpose::OriginCredentials,
            )?;
            let aad = credential_aad(key.id(), &context.object, request, attempt, metadata)?;
            let mut bytes = Zeroizing::new(vec![0; encrypted.ciphertext.len() - TAG_LEN]);
            key.open_credentials(
                &context.object.cache,
                encrypted.key_id,
                &encrypted.nonce.0,
                &aad,
                &encrypted.ciphertext,
                &mut bytes,
            )
            .map_err(Error::from)?;
            Some(Authorization::from_header(&bytes)?)
        } else {
            None
        };
        context.scope.check()?;
        Ok(ChargedOriginContext {
            context: OriginContext {
                object: context.object,
                metadata: context.metadata,
                authorization,
            },
            _reservation: output,
        })
    }
}

/// Rejected crypto work retains its owner and Racer policy failure.
pub struct CryptoSendFailure<T> {
    pub command: T,
    pub error: Error,
}
impl<T> From<racer_io::xthread::spsc::SendFailure<T>> for CryptoSendFailure<T> {
    fn from(failure: racer_io::xthread::spsc::SendFailure<T>) -> Self {
        Self {
            command: failure.command,
            error: failure.error.into(),
        }
    }
}
impl From<offload::Error> for Error {
    fn from(error: offload::Error) -> Self {
        match error {
            offload::Error::Stale => Self::StaleFlight,
            offload::Error::Runtime(error) => error.into(),
        }
    }
}
impl<T> From<offload::SendFailure<T>> for CryptoSendFailure<T> {
    fn from(failure: offload::SendFailure<T>) -> Self {
        Self {
            command: failure.command,
            error: failure.error.into(),
        }
    }
}
/// I/O-generated identity, independent of flights. Never reuse a sequence within
/// a pair generation; restart increments the generation and rejects late results.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct CryptoId {
    pub worker: WorkerId,
    pub generation: u64,
    pub sequence: u64,
}
impl offload::Identity for CryptoId {
    type Owner = WorkerId;
    fn owner(self) -> WorkerId {
        self.worker
    }
    fn generation(self) -> u64 {
        self.generation
    }
    fn sequence(self) -> u64 {
        self.sequence
    }
}
impl Ord for CryptoId {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.worker.0, self.generation, self.sequence).cmp(&(
            other.worker.0,
            other.generation,
            other.sequence,
        ))
    }
}
impl PartialOrd for CryptoId {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
/// Output capacity was admitted on I/O. The engine cannot reach Admission,
/// flights, metadata catalogs, storage services, or any I/O-owned Rc service graph.
pub enum CryptoInput {
    /// Authenticate owned headers and hops without touching page body bytes.
    VerifyEnvelope(Box<crate::peer::forwarding::EnvelopeJob>),
    /// Check the stored AEAD tag without allocating plaintext or decrypting.
    VerifyTag { ciphertext: CiphertextPage },
    /// Authenticate a sealed page and decrypt it straight into a host-read
    /// destination. Carries its own derived key, so it takes no key lease.
    DecryptInto(Box<crate::client::direct::DecryptInto>),
    /// `plaintext` is pooled storage of exactly the plaintext length,
    /// checked out by the requesting worker.
    Decrypt {
        ciphertext: CiphertextPage,
        plaintext: crate::memory::PlaintextBuf,
    },
    Encrypt {
        page: PageId,
        /// Cluster page size the plaintext was cut at.
        page_size: racer_wire::object::PageSize,
        plaintext: PlaintextBuffer,
        /// Aligned AEAD output checked out of the requesting worker's pool,
        /// already charged; the page is held as disk-aligned ciphertext.
        ciphertext: Box<crate::memory::CiphertextBuffer>,
    },
}
pub enum CryptoOutput {
    EnvelopeVerified(Box<crate::peer::forwarding::EnvelopeOutput>),
    TagVerified(CiphertextPage),
    /// Retain original ciphertext through completion too; I/O decides whether to
    /// retain it for peer copies/persistence after consuming the completion.
    Decrypted(VerifiedPage, CiphertextPage),
    Encrypted(VerifiedPage, CiphertextPage),
    /// The page is in the destination. The job returns so its ciphertext is
    /// released on I/O.
    DecryptedInto(Box<crate::client::direct::DecryptInto>),
}
/// Non-cloneable, pair-bound reservation of both submission and completion space.
/// Only the I/O endpoint can mint it. Failed submission returns the entire job.
/// ```compile_fail
/// use racer::security::CryptoPermit;
/// fn duplicate(permit: CryptoPermit) { let _second = permit.clone(); }
/// ```
pub struct CryptoPermit {
    pub(crate) send_sample: Option<crate::telemetry::Work>,

    measurement: Measurement,

    pub(crate) aead_failure: Option<crate::telemetry::AeadFailure>,

    reservation: offload::Permit<CryptoId>,
}
/// Per-job timing and integrity observations, published only at I/O completion.
#[derive(Default)]
struct Measurement {
    verify_only: bool,

    decrypt: bool,

    bytes: u64,

    submitted: Option<std::time::Instant>,

    queue_ns: Option<u64>,

    execution_ns: Option<u64>,

    rejection: Option<IntegrityRejection>,

    failure: Option<DecryptFailureMeta>,

    scope_failure: crate::telemetry::DecryptScopeFailure,

    /// Executed by a sibling helper rather than the lane's own.
    stolen: bool,

    /// NUMA node whose helpers should run the job, if any.
    node: Option<u16>,

    /// Forwarded to a helper on [`Self::node`] from another node's helper.
    forwarded: bool,
}
struct DecryptFailureMeta {
    request: RequestId,
    engine_ms: u64,
}
/// Exact failed integrity check, not a diagnosis of where bytes became invalid.
#[derive(Clone, Copy)]
pub(crate) enum IntegrityRejection {
    Aead,
}
fn elapsed_ns(now: std::time::Instant, start: std::time::Instant) -> u64 {
    now.saturating_duration_since(start)
        .as_nanos()
        .min(u128::from(u64::MAX)) as u64
}
impl CryptoPermit {
    /// Retain queue admission with fresh measurements and optional send sampling.
    fn new(
        reservation: offload::Permit<CryptoId>,
        send_sample: Option<crate::telemetry::Work>,
    ) -> Self {
        Self {
            send_sample,
            measurement: Measurement::default(),
            aead_failure: None,
            reservation,
        }
    }

    /// Start queue timing at each publication attempt, including a retry.
    fn submitted(&mut self, now: std::time::Instant) {
        self.measurement.submitted = Some(now);
    }

    /// Stop queue timing when the worker takes ownership, before execution.
    fn dequeued(&mut self, now: std::time::Instant) {
        self.measurement.queue_ns = self
            .measurement
            .submitted
            .map(|start| elapsed_ns(now, start));
    }

    /// Record elapsed execution even for failed or canceled accepted jobs.
    pub(crate) fn executed(&mut self, now: std::time::Instant, start: std::time::Instant) {
        self.measurement.execution_ns = Some(elapsed_ns(now, start));
    }

    /// Retain the exact integrity check that rejected this job.
    pub(crate) fn rejected(&mut self, rejection: IntegrityRejection) {
        self.measurement.rejection = Some(rejection);
    }
}
impl CryptoCompletion {
    /// Aggregate once on I/O dequeue, even for abandoned waiters. Started means
    /// execution observed through completion; engine loss is not a completion.
    fn record(&self, metrics: &crate::telemetry::Metrics) {
        use crate::telemetry::Event::*;
        let m = &self.permit.measurement;
        if m.verify_only {
            return;
        }
        let Some(execution) = m.execution_ns else {
            return;
        };
        let events = if m.decrypt {
            [
                CryptoDecryptStarted,
                CryptoDecryptSuccess,
                CryptoDecryptFailure,
                CryptoDecryptBytes,
                CryptoDecryptExecutionCount,
                CryptoDecryptExecutionNs,
                CryptoDecryptQueueCount,
                CryptoDecryptQueueNs,
            ]
        } else {
            [
                CryptoEncryptStarted,
                CryptoEncryptSuccess,
                CryptoEncryptFailure,
                CryptoEncryptBytes,
                CryptoEncryptExecutionCount,
                CryptoEncryptExecutionNs,
                CryptoEncryptQueueCount,
                CryptoEncryptQueueNs,
            ]
        };
        let success = matches!(self.outcome, CryptoOutcome::Completed(_));
        let amounts = [
            1,
            u64::from(success),
            u64::from(!success),
            if success { m.bytes } else { 0 },
            1,
            execution,
            u64::from(m.queue_ns.is_some()),
            m.queue_ns.unwrap_or(0),
        ];
        for (event, amount) in events.into_iter().zip(amounts) {
            metrics.record(event, amount);
        }
        if m.stolen {
            metrics.record(CryptoStolenJobs, 1);
        }
        if m.forwarded {
            metrics.record(crate::telemetry::Event::CryptoForwardedJobs, 1);
        }
        if m.decrypt
            && let CryptoOutcome::Failed { error, .. } = self.outcome
        {
            metrics.record(
                crate::telemetry::DecryptReason::new(error, m.rejection).event(),
                1,
            );
        }
        if let Some(rejection) = m.rejection {
            metrics.record(
                match rejection {
                    IntegrityRejection::Aead => CryptoDecryptAeadRejected,
                },
                1,
            );
        }
    }
}
pub struct CryptoJob {
    pub(crate) input: CryptoInput,
    pub(crate) key: Option<KeyLease>,
    pub(crate) scope: RequestScope,
    // Engine loss drops payload owners before releasing diagnostic admission.
    pub(crate) permit: CryptoPermit,
}
impl CryptoPermit {
    pub fn job(mut self, input: CryptoInput, key: KeyLease, scope: RequestScope) -> CryptoJob {
        use racer_io::ring::IoBuffer;
        self.measurement.verify_only = matches!(
            input,
            CryptoInput::VerifyTag { .. } | CryptoInput::VerifyEnvelope(_)
        );
        self.measurement.decrypt = matches!(input, CryptoInput::Decrypt { .. });
        self.measurement.bytes = match &input {
            CryptoInput::VerifyEnvelope(_) => 0,
            CryptoInput::DecryptInto(job) => job.len(),
            CryptoInput::Encrypt { plaintext, .. } => {
                plaintext.bytes().map_or(0, |b| b.len() as u64)
            }
            CryptoInput::Decrypt { ciphertext, .. } | CryptoInput::VerifyTag { ciphertext } => {
                u64::from(ciphertext.envelope().plaintext_length)
            }
        };
        CryptoJob {
            permit: self,
            input,
            key: Some(key),
            scope,
        }
    }
}
impl CryptoJob {
    pub fn id(&self) -> CryptoId {
        self.permit.reservation.id()
    }
}
impl offload::Reserved<CryptoId> for CryptoJob {
    fn permit(&self) -> &offload::Permit<CryptoId> {
        &self.permit.reservation
    }
}
/// Failed/canceled work returns its input allocations and reservations intact.
/// Successful work transfers those reservations to the output page leases.
pub enum CryptoOutcome {
    Completed(CryptoOutput),
    Failed { input: CryptoInput, error: Error },
}
/// Only the engine may create a completion after it stops accessing input.
/// The key and permit survive success AND failure until I/O consumes the result.
pub struct CryptoCompletion {
    pub(crate) outcome: CryptoOutcome,
    pub(crate) permit: CryptoPermit,
    pub(crate) _key: Option<KeyLease>,
}
impl CryptoCompletion {
    fn decrypt_failure(&self, reap_ms: u64) -> Option<crate::telemetry::DecryptFailure> {
        let m = &self.permit.measurement;
        if !m.decrypt || m.verify_only || m.execution_ns.is_none() {
            return None;
        }
        let CryptoOutcome::Failed { input, error } = &self.outcome else {
            return None;
        };
        Some(crate::telemetry::DecryptFailure {
            id: self.id(),
            error: *error,
            reason: crate::telemetry::DecryptReason::new(*error, m.rejection),
            request: m.failure.as_ref().map(|f| f.request),
            page: match input {
                CryptoInput::Decrypt { ciphertext, .. } => {
                    Some(ciphertext.envelope().page.number.0)
                }
                CryptoInput::DecryptInto(job) => Some(job.page_number()),
                _ => None,
            },
            engine_ms: m.failure.as_ref().map(|f| f.engine_ms),
            reap_ms,
            scope_failure: m.scope_failure,
            queue_ns: m.queue_ns,
            execution_ns: m.execution_ns,
        })
    }

    pub fn id(&self) -> CryptoId {
        self.permit.reservation.id()
    }
}
impl offload::Reserved<CryptoId> for CryptoCompletion {
    fn permit(&self) -> &offload::Permit<CryptoId> {
        &self.permit.reservation
    }
}
/// Endpoints move to their respective threads before constructing local services.
/// They are not Clone: exactly one producer/consumer exists in each direction.
pub struct IoCryptoPort {
    queue: offload::ClientPort<CryptoId, CryptoJob, CryptoCompletion>,
}
pub struct CryptoPort {
    queue: offload::WorkerPort<CryptoId, CryptoJob, CryptoCompletion>,
}
/// Crypto-thread resources, independent of the I/O worker service graph.
/// Exactly one of `port` and `share` is set.
pub struct CryptoRuntime {
    /// Unique lane worker endpoint for a standalone engine.
    pub port: Option<CryptoPort>,
    /// Shared helper identity; any helper of `share` runs any lane's jobs.
    pub share: Option<(Arc<CryptoShare>, usize)>,
    /// The crypto thread's clock and entropy.
    pub ctx: racer_io::WorkerCtx,
}
impl CryptoRuntime {
    /// Standalone engine endpoint used by tests, DST, and non-shared runtimes.
    pub fn new(port: CryptoPort, ctx: racer_io::WorkerCtx) -> Self {
        Self {
            port: Some(port),
            share: None,
            ctx,
        }
    }
    /// One identical helper of a per-NUMA-node share. `helper` is unique
    /// within `share`.
    pub fn shared(share: Arc<CryptoShare>, helper: usize, ctx: racer_io::WorkerCtx) -> Self {
        Self {
            port: None,
            share: Some((share, helper)),
            ctx,
        }
    }
}
/// Allocate fixed-capacity handoffs without starting either service.
pub fn pair(
    worker: WorkerId,
    generation: u64,
    capacity: NonZeroUsize,
) -> (IoCryptoPort, CryptoPort) {
    try_pair(worker, generation, capacity).expect("validated crypto queue capacity")
}
/// Fallible allocation for operational startup and untrusted configuration.
pub fn try_pair(
    worker: WorkerId,
    generation: u64,
    capacity: NonZeroUsize,
) -> Result<(IoCryptoPort, CryptoPort)> {
    let (client, worker) = offload::try_pair(
        CryptoId {
            worker,
            generation,
            sequence: 0,
        },
        capacity,
    )?;
    Ok((IoCryptoPort { queue: client }, CryptoPort { queue: worker }))
}
impl IoCryptoPort {
    /// Atomically reserve both directions. Saturation parks with a wakeup rather
    /// than holding a job-only slot. Reject wrong-worker/stale IDs.
    pub fn poll_reserve(&self, cx: &mut Context<'_>, id: CryptoId) -> Poll<Result<CryptoPermit>> {
        self.queue.poll_reserve(cx, id).map(|result| {
            result
                .map(|reservation| CryptoPermit::new(reservation, None))
                .map_err(Into::into)
        })
    }
    /// Rejected submission returns all ownership; accepted jobs outlive waiters.
    #[allow(clippy::result_large_err)] // Return the owned job without allocating on rejection.
    pub fn try_submit(
        &self,
        job: CryptoJob,
    ) -> std::result::Result<(), CryptoSendFailure<CryptoJob>> {
        // Capture at publication attempt, not reservation. Retry overwrites it.
        self.queue
            .try_submit(job, |job| {
                job.permit.submitted(job.scope.clock().now());
            })
            .map_err(Into::into)
    }
    /// Drain even abandoned/stale completions before returning their credits.
    pub fn poll_completion(&self, cx: &mut Context<'_>) -> Poll<Result<Option<CryptoCompletion>>> {
        self.queue.poll_completion(cx).map_err(Into::into)
    }
    /// Refuse new reservations/submissions, but keep completions available.
    pub fn close_submissions(&self) -> Result<()> {
        self.queue.close_submissions();
        Ok(())
    }
}
impl CryptoPort {
    /// Worker-level wake registration independent of per-operation polling.
    pub fn register_driver(&self, waker: &Waker) {
        self.queue.register_driver(waker);
    }
    /// None means closed and all accepted jobs consumed, not temporarily empty.
    pub fn poll_job(&mut self, cx: &mut Context<'_>) -> Poll<Result<Option<CryptoJob>>> {
        let result = self.queue.poll_job(cx).map_err(Into::into);
        match result {
            Poll::Ready(Ok(Some(mut job))) => {
                job.permit.dequeued(job.scope.clock().now());
                Poll::Ready(Ok(Some(job)))
            }
            other => other,
        }
    }
    /// Reserved completion slots survive drain; failure returns engine ownership.
    #[allow(clippy::result_large_err)] // Preserve allocation-free ownership return on backpressure.
    pub fn complete(
        &mut self,
        completion: CryptoCompletion,
    ) -> std::result::Result<(), CryptoSendFailure<CryptoCompletion>> {
        self.queue.complete(completion).map_err(Into::into)
    }
}
/// Local submission facade driven by the worker, not by the waiting future.
/// Future drop abandons delivery only; completion reap fences retained resources.
/// I/O checks generation/sequence before delivery and never publishes stale work.
pub struct CryptoClient {
    observer: RefCell<crate::telemetry::Observer>,

    port: IoCryptoPort,

    metrics: RefCell<Option<crate::telemetry::Metrics>>,

    executor: offload::Client<CryptoId, CryptoCompletion, RequestScope>,

    /// Notification batching exists only during a complete steady-state owner
    /// turn. Lifecycle and standalone callers retain immediate helper wakes.
    batching: Cell<bool>,

    /// Latest quietly published identity. Submission and completion callbacks
    /// may reenter, so never overwrite a newer accepted identity with an older one.
    notify: Cell<Option<CryptoId>>,
}

/// A whole owner turn, not a future poll. Drop always releases deferred wakes,
/// including service errors and unwinds. It never abandons accepted work.
pub(crate) struct CryptoTurn<'a>(&'a CryptoClient);

impl Drop for CryptoTurn<'_> {
    fn drop(&mut self) {
        self.0.batching.set(false);
        if self.0.notify.take().is_some() {
            self.0.port.queue.notify_worker();
        }
    }
}

impl CryptoClient {
    pub(crate) fn begin_turn(&self) -> CryptoTurn<'_> {
        assert!(!self.batching.replace(true), "nested crypto owner turn");
        CryptoTurn(self)
    }

    pub(crate) fn verify_envelope<'a>(
        &'a self,
        job: Box<crate::peer::forwarding::EnvelopeJob>,
        scope: &'a RequestScope,
    ) -> Operation<'a, CryptoOutput> {
        self.execute_inner(CryptoInput::VerifyEnvelope(job), None, scope, None)
    }
    /// Decrypt a sealed page into a host-read destination on the crypto
    /// worker. Returns the job once the page is authenticated and written.
    pub(crate) async fn decrypt_into(
        &self,
        job: Box<crate::client::direct::DecryptInto>,
        scope: &RequestScope,
    ) -> Result<Box<crate::client::direct::DecryptInto>> {
        match self
            .execute_inner(CryptoInput::DecryptInto(job), None, scope, None)
            .await?
        {
            CryptoOutput::DecryptedInto(job) => Ok(job),
            _ => Err(Error::Internal),
        }
    }
    pub fn new(port: IoCryptoPort) -> Self {
        let executor = offload::Client::new(NonZeroUsize::new(port.queue.capacity()).unwrap());
        Self {
            observer: RefCell::new(crate::telemetry::Observer::default()),
            port,
            metrics: RefCell::new(None),
            executor,
            batching: Cell::new(false),
            notify: Cell::new(None),
        }
    }
    /// Install the I/O writer before admission; crypto never writes this shard.
    pub(crate) fn set_metrics(&self, metrics: crate::telemetry::Metrics) {
        *self.metrics.borrow_mut() = Some(metrics);
    }
    pub(crate) fn set_failure_observer(&self, observer: crate::telemetry::Observer) {
        *self.observer.borrow_mut() = observer;
    }
    /// Reserve both queue slots and register before enqueue. Sequence overflow
    /// requires drain/restart, never wrap. The owned job retains the original scope.
    pub fn execute<'a>(
        &'a self,
        input: CryptoInput,
        key: KeyLease,
        scope: &'a RequestScope,
    ) -> Operation<'a, CryptoOutput> {
        self.execute_sample(input, key, scope, None)
    }
    pub(crate) fn execute_sample<'a>(
        &'a self,
        input: CryptoInput,
        key: KeyLease,
        scope: &'a RequestScope,
        sample: Option<crate::telemetry::Work>,
    ) -> Operation<'a, CryptoOutput> {
        self.execute_inner(input, Some(key), scope, sample)
    }
    fn execute_inner<'a>(
        &'a self,
        input: CryptoInput,
        key: Option<KeyLease>,
        scope: &'a RequestScope,
        sample: Option<crate::telemetry::Work>,
    ) -> Operation<'a, CryptoOutput> {
        Box::pin(async move {
            let completion = self
                .executor
                .execute_with(
                    &self.port.queue,
                    scope,
                    scope.clock().now(),
                    |sequence| CryptoId {
                        worker: self.port.queue.identity().worker,
                        generation: self.port.queue.identity().generation,
                        sequence,
                    },
                    |reservation| {
                        if let Some(sample) = &sample {
                            sample.identify(reservation.id());
                        }
                        let mut permit = CryptoPermit::new(reservation, sample);
                        if let Some(key) = key {
                            permit.job(input, key, scope.clone())
                        } else if let CryptoInput::DecryptInto(job) = &input {
                            permit.measurement.decrypt = true;
                            permit.measurement.bytes = job.len();
                            permit.measurement.node = job.node;
                            CryptoJob {
                                input,
                                key: None,
                                scope: scope.clone(),
                                permit,
                            }
                        } else {
                            permit.measurement.verify_only = true;
                            CryptoJob {
                                input,
                                key: None,
                                scope: scope.clone(),
                                permit,
                            }
                        }
                    },
                    #[allow(clippy::result_large_err)]
                    // Rejection must return the owned job without allocating.
                    |job| {
                        let before = |job: &mut CryptoJob| {
                            job.permit.submitted(job.scope.clock().now());
                        };
                        if self.batching.get() {
                            let id = job.id();
                            self.port.queue.try_submit_deferred(job, before)?;
                            self.notify
                                .set(Some(self.notify.get().map_or(id, |last| last.max(id))));
                            Ok(())
                        } else {
                            self.port.queue.try_submit(job, before)
                        }
                    },
                )
                .await?;
            match completion.outcome {
                CryptoOutcome::Completed(output) => Ok(output),
                CryptoOutcome::Failed { error, .. } => Err(error),
            }
        })
    }
    /// I/O reaps even when no user futures remain, before admitting more work.
    pub fn poll_budgeted(&self, work_budget: usize) -> Result<()> {
        self.executor
            .poll_budgeted(&self.port.queue, work_budget, |completion| {
                self.observe(completion)
            })
    }
    /// Record application telemetry on the owning I/O shard before delivery.
    fn observe(&self, completion: &CryptoCompletion) {
        if let Some(metrics) = self.metrics.borrow().as_ref() {
            completion.record(metrics);
            if let CryptoOutcome::Completed(CryptoOutput::DecryptedInto(job)) = &completion.outcome
            {
                metrics.record(crate::telemetry::Event::HostReadDirectDecrypt, 1);
                metrics.record(
                    crate::telemetry::Event::HostReadDirectDecryptBytes,
                    job.len(),
                );
                if job.fused() {
                    metrics.record(crate::telemetry::Event::HostReadFusedDecrypt, 1);
                }
                for event in job.numa.iter().flat_map(|numa| numa.events()) {
                    metrics.record(event, 1);
                }
            }
        }
        let observer = self.observer.borrow();
        if let Some(reap_ms) = observer.unix_millis()
            && let Some(failure) = completion.decrypt_failure(reap_ms)
        {
            observer.record_decrypt(failure);
        }
        drop(observer);
        let id = completion.id();
        if let Some(sample) = &completion.permit.send_sample {
            sample.finish(match &completion.outcome {
                CryptoOutcome::Failed { error, .. } => Some(*error),
                _ => None,
            });
            // Permit retains the owner through reap and completion consumption.
        }
        if let Some(failure) = completion.permit.aead_failure {
            self.observer.borrow().record_aead(id, failure);
        }
    }
    pub fn outstanding(&self) -> usize {
        self.port.queue.outstanding()
    }
    pub fn register_driver(&self, waker: &Waker) {
        self.port.queue.register_driver(waker);
    }
    pub fn close_submissions(&self) -> Result<()> {
        self.port.close_submissions()
    }
    /// Deadline cancels delivery, not the ownership fence. Keep polling until all
    /// accepted jobs complete; a timeout cannot authorize dropping live buffers.
    pub fn drain<'a>(&'a self, scope: &'a RequestScope) -> Operation<'a, ()> {
        Box::pin(self.executor.drain(&self.port.queue, scope, |completion| {
            self.observe(completion)
        }))
    }
}
#[cfg(test)]
mod tests {
    mod batching;

    use super::*;
    use crate::lifecycle::Service;
    use crate::model::*;
    use racer_wire::control::CacheId;
    use racer_wire::control::KeyId;

    /// Publication retries reset only queue timing, not execution or ownership.
    #[test]
    fn permit_bookkeeping_preserves_missing_submission_and_retry_timing() {
        use std::time::Duration;

        let clock = racer_io::SimClock::new(817);
        let env = racer_io::Env::new(racer_io::Driver::Uring, clock.ctx(0));
        let (port, _worker) = pair(WorkerId(0), 1, NonZeroUsize::new(1).unwrap());
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        let id = CryptoId {
            worker: WorkerId(0),
            generation: 1,
            sequence: 0,
        };
        let Poll::Ready(Ok(mut permit)) = port.poll_reserve(&mut cx, id) else {
            panic!("initial permit must be available");
        };
        assert!(permit.send_sample.is_none());
        assert!(permit.aead_failure.is_none());
        assert_eq!(permit.measurement.execution_ns, None);
        permit.dequeued(env.ctx.now());
        assert_eq!(permit.measurement.queue_ns, None);
        permit.submitted(env.ctx.now());
        clock.advance(Duration::from_nanos(11));
        permit.submitted(env.ctx.now());
        clock.advance(Duration::from_nanos(7));
        permit.dequeued(env.ctx.now());
        assert_eq!(permit.measurement.queue_ns, Some(7));
        let start = env.ctx.now();
        clock.advance(Duration::from_nanos(5));
        permit.executed(env.ctx.now(), start);
        permit.rejected(IntegrityRejection::Aead);
        assert_eq!(permit.measurement.execution_ns, Some(5));
        assert!(matches!(
            permit.measurement.rejection,
            Some(IntegrityRejection::Aead)
        ));
        assert_eq!(permit.reservation.id(), id);
        assert_eq!(port.queue.outstanding(), 1);
        drop(permit);
        assert_eq!(port.queue.outstanding(), 0);
    }

    /// Identical sensitive fields remain distinct owners without changing bytes.
    #[test]
    fn opaque_field_construction_copies_without_sharing_sensitive_storage() {
        let mut source = b"private\xff".to_vec();
        let authorization = Authorization::from_header(&source).unwrap();
        let metadata = OpaqueMetadata::from_header(&source).unwrap();
        assert_ne!(authorization.bytes.as_ptr(), source.as_ptr());
        assert_ne!(metadata.bytes.as_ptr(), authorization.bytes.as_ptr());
        source.fill(0);
        assert_eq!(authorization.expose_for_origin(), b"private\xff");
        assert_eq!(metadata.as_header(), b"private\xff");
        drop(authorization);
        assert_eq!(metadata.as_header(), b"private\xff");
    }

    #[test]
    fn opaque_context_round_trips_non_utf8_without_normalization() {
        let bytes = b"opaque,  credential\\\"\xff";
        let authorization = Authorization::from_header(bytes).unwrap();
        let metadata = OpaqueMetadata::from_header(bytes).unwrap();
        assert_eq!(authorization.expose_for_origin(), bytes);
        assert_eq!(metadata.as_header(), bytes);
        let context = OriginContext {
            object: ObjectId {
                cache: CacheId("cache".into()),
                key: CacheKey([0; 32]),
            },
            authorization: Some(authorization),
            metadata: Some(metadata),
        };
        assert_eq!(format!("{context:?}"), "OriginContext([redacted])");
        assert_eq!(
            format!("{:#?}", context.authorization.unwrap()),
            "Authorization([redacted])"
        );
        assert_eq!(
            format!("{:#?}", context.metadata.unwrap()),
            "OpaqueMetadata([redacted])"
        );
    }
    #[test]
    fn context_rejects_present_empty_controls_padding_and_oversize() {
        for bytes in [
            b"".as_slice(),
            b" leading",
            b"trailing ",
            b"a\tb",
            b"a\rb",
            b"a\nb",
            b"a\0b",
            b"a\x7fb",
        ] {
            assert!(matches!(
                Authorization::from_header(bytes),
                Err(Error::InvalidRequest)
            ));
            assert!(matches!(
                OpaqueMetadata::from_header(bytes),
                Err(Error::InvalidRequest)
            ));
        }
        for length in [MAX_FIELD_BYTES, MAX_FIELD_BYTES + 1] {
            let bytes = vec![b'x'; length];
            assert_eq!(
                Authorization::from_header(&bytes).is_ok(),
                length == MAX_FIELD_BYTES
            );
            assert_eq!(
                OpaqueMetadata::from_header(&bytes).is_ok(),
                length == MAX_FIELD_BYTES
            );
        }
    }
    #[test]
    fn sensitive_storage_uses_zeroizing_owners() {
        fn zeroizing(_: &Zeroizing<Vec<u8>>) {}
        zeroizing(&Authorization::from_header(b"secret").unwrap().bytes);
        zeroizing(&OpaqueMetadata::from_header(b"private").unwrap().bytes);
    }
    mod credentials {
        use super::*;
        use crate::model::CacheKey;
        use racer_wire::control::CacheId;

        #[test]
        fn local_context_is_independently_charged_and_keeps_exact_sensitive_fields() {
            let env = racer_io::Env::host();
            let keys = Rc::new(crate::test_support::security::keys(&env));
            let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
                crate::test_support::cluster::config(false).limits,
            )));
            let crypto =
                CredentialCrypto::new(keys, admission.clone(), racer_io::WorkerCtx::host().rng);
            let scope = RequestScope::host(
                RequestId([4; 16]),
                std::time::Instant::now() + std::time::Duration::from_secs(5),
            )
            .unwrap();
            let context = OriginContext {
                object: ObjectId {
                    cache: CacheId("00000000-0000-4000-8000-000000000001".into()),
                    key: CacheKey([3; 32]),
                },
                metadata: Some(OpaqueMetadata::from_header(b"meta\xff").unwrap()),
                authorization: Some(Authorization::from_header(b"opaque\x80").unwrap()),
            };
            let first = crypto.local_context(&context, &scope).unwrap();
            let used = admission.used(ResourceClass::RequestContext);
            let second = crypto.local_context(&context, &scope).unwrap();
            assert_eq!(admission.used(ResourceClass::RequestContext), 2 * used);
            drop(context);
            assert_eq!(
                first.authorization.as_ref().unwrap().expose_for_origin(),
                b"opaque\x80"
            );
            assert_eq!(second.metadata.as_ref().unwrap().as_header(), b"meta\xff");
            scope.cancel().unwrap();
            assert!(matches!(
                crypto.local_context(&first, &scope),
                Err(Error::Canceled)
            ));
            drop((first, second));
            assert_eq!(admission.used(ResourceClass::RequestContext), 0);
        }
        fn scope() -> RequestScope {
            RequestScope::host(
                RequestId([1; 16]),
                std::time::Instant::now() + std::time::Duration::from_secs(10),
            )
            .unwrap()
        }
        fn origin() -> OriginContext {
            OriginContext {
                object: ObjectId {
                    cache: CacheId(crate::test_support::security::CACHE.into()),
                    key: CacheKey([3; 32]),
                },
                metadata: Some(OpaqueMetadata::from_header(b"opaque,  \xff").unwrap()),
                authorization: Some(Authorization::from_header(b"Bearer exact  \xfe").unwrap()),
            }
        }
        #[test]
        fn exact_roundtrip_nonce_freshness_admission_and_cancellation() {
            let env = racer_io::Env::host();
            let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
                crate::test_support::cluster::config(false).limits,
            )));
            let crypto = CredentialCrypto::new(
                Rc::new(crate::test_support::security::keys(&env)),
                admission.clone(),
                racer_io::WorkerCtx::host().rng,
            );
            let original = origin();
            let scope = scope();
            let attempt = AttemptId([4; 16]);
            let first = crypto.seal(&original, attempt, &scope).unwrap();
            let second = crypto.seal(&original, attempt, &scope).unwrap();
            assert_ne!(
                first.authorization.as_ref().unwrap().nonce,
                second.authorization.as_ref().unwrap().nonce
            );
            drop(second);
            let clear = crypto.open_charged(first, scope.request, attempt).unwrap();
            assert_eq!(
                clear.authorization.as_ref().unwrap().expose_for_origin(),
                b"Bearer exact  \xfe"
            );
            assert_eq!(
                clear.metadata.as_ref().unwrap().as_header(),
                b"opaque,  \xff"
            );
            assert!(admission.used(ResourceClass::RequestContext) > 0);
            drop(clear);
            assert_eq!(admission.used(ResourceClass::RequestContext), 0);
            scope.cancel().unwrap();
            assert!(matches!(
                crypto.seal(&original, attempt, &scope),
                Err(Error::Canceled)
            ));
            assert_eq!(admission.used(ResourceClass::RequestContext), 0);
            let mut limits = crate::test_support::cluster::config(false).limits;
            limits.request_context_bytes = std::num::NonZeroUsize::new(1).unwrap();
            let crypto = CredentialCrypto::new(
                Rc::new(crate::test_support::security::keys(&env)),
                Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(limits))),
                racer_io::WorkerCtx::host().rng,
            );
            assert!(matches!(
                crypto.seal(&original, attempt, &self::scope()),
                Err(Error::Overloaded)
            ));
        }
        #[test]
        fn absent_authorization_is_charged_and_expired_context_is_rejected() {
            let env = racer_io::Env::host();
            let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
                crate::test_support::cluster::config(false).limits,
            )));
            let crypto = CredentialCrypto::new(
                Rc::new(crate::test_support::security::keys(&env)),
                admission.clone(),
                racer_io::WorkerCtx::host().rng,
            );
            let mut original = origin();
            original.authorization = None;
            let scope = scope();
            let attempt = AttemptId([4; 16]);
            let sealed = crypto.seal(&original, attempt, &scope).unwrap();
            assert!(sealed.authorization.is_none());
            assert!(admission.used(ResourceClass::RequestContext) > 0);
            let clear = crypto.open_charged(sealed, scope.request, attempt).unwrap();
            assert!(clear.authorization.is_none());
            assert_eq!(
                clear.metadata.as_ref().unwrap().as_header(),
                b"opaque,  \xff"
            );
            drop(clear);
            assert_eq!(admission.used(ResourceClass::RequestContext), 0);
            let sealed = crypto.seal(&original, attempt, &scope).unwrap();
            scope.cancel().unwrap();
            assert!(matches!(
                crypto.open_charged(sealed, scope.request, attempt),
                Err(Error::Canceled)
            ));
            assert_eq!(admission.used(ResourceClass::RequestContext), 0);
        }
        #[test]
        fn rejects_substitution_and_distinguishes_absent_from_empty() {
            let env = racer_io::Env::host();
            let crypto = CredentialCrypto::new(
                Rc::new(crate::test_support::security::keys(&env)),
                Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
                    crate::test_support::cluster::config(false).limits,
                ))),
                racer_io::WorkerCtx::host().rng,
            );
            let original = origin();
            let scope = scope();
            let attempt = AttemptId([4; 16]);
            for index in 0..8 {
                let mut sealed = crypto.seal(&original, attempt, &scope).unwrap();
                match index {
                    0 => sealed.object.key.0[0] ^= 1,
                    1 => sealed.metadata = None,
                    2 => sealed.authorization.as_mut().unwrap().ciphertext[0] ^= 1,
                    3 => sealed.authorization.as_mut().unwrap().nonce.0[0] ^= 1,
                    4 => sealed.request.0[0] ^= 1,
                    5 => sealed.attempt.0[0] ^= 1,
                    6 => sealed
                        .authorization
                        .as_mut()
                        .unwrap()
                        .ciphertext
                        .truncate(TAG_LEN - 1),
                    _ => sealed
                        .authorization
                        .as_mut()
                        .unwrap()
                        .ciphertext
                        .truncate(TAG_LEN),
                }
                assert!(crypto.open_charged(sealed, scope.request, attempt).is_err());
            }
            assert_ne!(
                *credential_aad(
                    KeyId([1; 16]),
                    &original.object,
                    scope.request,
                    attempt,
                    None
                )
                .unwrap(),
                *credential_aad(
                    KeyId([1; 16]),
                    &original.object,
                    scope.request,
                    attempt,
                    Some(b"")
                )
                .unwrap()
            );
        }
        #[test]
        fn seal_borrows_inputs_and_returns_an_independent_owner() {
            // Independent input lifetimes; the result cannot borrow any of them.
            let _: for<'crypto, 'origin, 'scope> fn(
                &'crypto CredentialCrypto,
                &'origin OriginContext,
                AttemptId,
                &'scope RequestScope,
            ) -> Result<PeerOriginContext> = CredentialCrypto::seal;
            fn owned<T: Send + 'static>() {}
            owned::<PeerOriginContext>();
        }
    }
    mod crypto {
        //! Owned page-AEAD handoff between one I/O shard and its crypto engine endpoint.
        //! Multiple endpoints can share a NUMA-local crypto execution thread.
        //!
        //! Queue ownership and completion admission are independent of waiting futures.
        //! Admission stays on I/O. Reserve a job slot AND its eventual completion slot
        //! before enqueueing. The permit follows the job through completion consumption,
        //! so cancellation, an abandoned future, or shutdown cannot reclaim its capacity,
        //! buffers, or key early. Completion publication never waits for new admission.
        //!
        //! All polling must register the waker and recheck state before returning Pending.
        //! Enqueue wakes crypto; completion wakes I/O; consumption wakes capacity waiters;
        //! close wakes both sides. Neither side spins or blocks awaiting the other. This
        //! is required even when both OS threads share one allowed CPU.
        //!
        //! Queue timing measures accepted submission to crypto dequeue, excluding permit
        //! waits and execution. I/O records each measured execution once on completion
        //! reap, including failed, canceled, or abandoned work reaching that path. Queued
        //! or in-flight work and engine loss without completion are not yet counted.
        //! The racer_crypto_{encrypt,decrypt}_queue_nanoseconds_{sum,count} counters yield
        //! mean wait in milliseconds as rate(sum) / rate(count) / 1e6. For a fleet mean,
        //! sum each rate across instances before dividing. Zero count rate has no defined
        //! mean; these counters provide neither percentiles nor current queue age or total
        //! request latency.

        use crate::security::*;
        use racer_wire::control::CacheId;

        #[cfg(test)]
        mod measurement {
            //! Measurement correctness scenarios using the real page engine.
            use super::tests::input;
            use super::tests::keyring;
            use super::*;
            use crate::admission::ResourceClass;
            use crate::memory::BufferPool;
            use crate::model::Nonce;
            use crate::model::PageEnvelope;
            use crate::model::*;
            use crate::security::PageCryptoEngine;
            use crate::security::page_aad;
            use crate::telemetry::Event;
            use crate::telemetry::Event::*;
            use crate::telemetry::Metrics;
            use racer_crypto::TAG_LEN;
            use racer_io::ring::IoBuffer;
            use std::rc::Rc;
            use std::time::Duration;
            use std::time::Instant;

            fn page() -> PageId {
                PageId {
                    version: ObjectVersion {
                        object: ObjectId {
                            cache: CacheId("00000000-0000-4000-8000-000000000003".into()),
                            key: CacheKey([0; 32]),
                        },
                        etag: StrongEtag::test_value("measurement"),
                    },
                    number: PageNumber(0),
                }
            }
            fn envelope(size: usize) -> PageEnvelope {
                PageEnvelope {
                    page_size: racer_wire::object::PageSize::DEFAULT,
                    cipher: crate::model::PageCipher::Xaes256Gcm,
                    page: page(),
                    key_id: crate::model::key_id_from_generation(1, 1).unwrap(),
                    nonce: Nonce(crate::test_support::test_vector([2; 24])),
                    plaintext_length: size as u32,
                    ciphertext_length: size as u32 + 16,
                }
            }

            fn validate(result: &CryptoCompletion, size: usize) {
                if let CryptoOutcome::Completed(output) = &result.outcome {
                    let (CryptoOutput::Encrypted(plain, ciphertext)
                    | CryptoOutput::Decrypted(plain, ciphertext)) = output
                    else {
                        panic!("AEAD measurement received verify-only output");
                    };
                    assert_eq!(plain.bytes().len(), size);
                    assert_eq!(ciphertext.bytes().len(), size + 16);
                    assert_eq!(plain.bytes()[0], 7);
                    assert_eq!(plain.bytes()[size - 1], 7);
                }
            }
            fn lifecycle(env: &racer_io::Env, size: usize, paired: bool, operation: &str) {
                let inputs = MeasurementInputs::new(size, operation);
                let admission = &inputs.admission;
                let cache = &inputs.page.version.object.cache;
                let keys = tests::keyring(env);
                let iterations = 16;
                let concurrency = if paired { 8 } else { 1 };
                let (io, mut engine) =
                    pair(WorkerId(0), 0, NonZeroUsize::new(concurrency).unwrap());
                let thread = if paired {
                    Some(std::thread::spawn(move || {
                        loop {
                            let job = futures::executor::block_on(futures::future::poll_fn(|cx| {
                                engine.poll_job(cx)
                            }))
                            .unwrap();
                            let Some(job) = job else { break };
                            assert!(
                                engine
                                    .complete(PageCryptoEngine::process(
                                        job,
                                        &racer_io::WorkerCtx::host()
                                    ))
                                    .is_ok()
                            );
                        }
                    }))
                } else {
                    None
                };
                let scope = RequestScope::host(
                    RequestId([0; 16]),
                    Instant::now() + Duration::from_secs(240),
                )
                .unwrap();
                let mut failures = 0;
                let mut completed = 0;
                for i in 0..iterations {
                    let input = inputs.input(operation);
                    let permit = futures::executor::block_on(futures::future::poll_fn(|cx| {
                        io.poll_reserve(
                            cx,
                            CryptoId {
                                worker: WorkerId(0),
                                generation: 0,
                                sequence: i as u64,
                            },
                        )
                    }))
                    .unwrap();
                    let job = permit.job(
                        input,
                        keys.active(cache, racer_crypto::identity::KeyPurpose::Page)
                            .unwrap(),
                        scope.clone(),
                    );
                    if paired {
                        assert!(io.try_submit(job).is_ok());
                    } else {
                        let result = PageCryptoEngine::process(job, &racer_io::WorkerCtx::host());
                        validate(&result, size);
                        failures +=
                            usize::from(matches!(result.outcome, CryptoOutcome::Failed { .. }));
                        drop(result);
                        completed += 1;
                    }
                    if paired && (i + 1 - completed == concurrency || i + 1 == iterations) {
                        while completed <= i {
                            let result =
                                futures::executor::block_on(futures::future::poll_fn(|cx| {
                                    io.poll_completion(cx)
                                }))
                                .unwrap()
                                .unwrap();
                            validate(&result, size);
                            failures +=
                                usize::from(matches!(result.outcome, CryptoOutcome::Failed { .. }));
                            drop(result);
                            completed += 1;
                        }
                    }
                }
                io.close_submissions().unwrap();
                if let Some(thread) = thread {
                    thread.join().unwrap();
                }
                assert_eq!(
                    failures,
                    if operation == "bad_tag" {
                        iterations
                    } else {
                        0
                    }
                );
                assert_eq!(admission.used(ResourceClass::Plaintext), 0);
                assert_eq!(admission.used(ResourceClass::Ciphertext), 0);
            }

            #[test]
            fn lifecycle_setup_preserves_success_failure_and_quota_cleanup() {
                let env = racer_io::Env::host();
                for paired in [false, true] {
                    for operation in ["encrypt", "decrypt", "bad_tag"] {
                        lifecycle(&env, 4095, paired, operation);
                    }
                }
            }

            /// Full client submission, waiter registration, real paired execution, I/O reap,
            /// result delivery, and cleanup for both encrypt and decrypt attribution.
            fn accounting_sample(
                env: &racer_io::Env,
                size: usize,
                decrypt: bool,
                iterations: usize,
            ) {
                let operation = if decrypt { "decrypt" } else { "encrypt" };
                let inputs = MeasurementInputs::new(size, operation);
                let admission = &inputs.admission;
                let keys = tests::keyring(env);
                let cache = &inputs.page.version.object.cache;
                let metrics = Metrics::default();
                let (io, mut engine) = pair(WorkerId(0), 0, NonZeroUsize::new(8).unwrap());
                let client = CryptoClient::new(io);
                client.set_metrics(metrics.clone());
                let thread_ctx = env.ctx.clone();
                let thread = std::thread::spawn(move || {
                    let env = racer_io::Env::new(racer_io::Driver::Uring, thread_ctx);
                    while let Some(job) =
                        futures::executor::block_on(futures::future::poll_fn(|cx| {
                            engine.poll_job(cx)
                        }))
                        .unwrap()
                    {
                        assert!(
                            engine
                                .complete(PageCryptoEngine::process(job, &env.ctx))
                                .is_ok()
                        );
                    }
                });
                let scope = RequestScope::on(
                    &env.ctx.clock,
                    RequestId([0; 16]),
                    env.ctx.now() + Duration::from_secs(240),
                )
                .unwrap();
                for batch in (0..iterations).step_by(8) {
                    let operations = (batch..(batch + 8).min(iterations)).map(|_| async {
                        let input = inputs.input(operation);
                        let output = client
                            .execute(
                                input,
                                keys.active(cache, racer_crypto::identity::KeyPurpose::Page)
                                    .unwrap(),
                                &scope,
                            )
                            .await
                            .unwrap();
                        let (CryptoOutput::Encrypted(plain, cipher)
                        | CryptoOutput::Decrypted(plain, cipher)) = &output
                        else {
                            panic!("AEAD measurement received verify-only output");
                        };
                        assert_eq!(plain.bytes().len(), size);
                        assert_eq!((plain.bytes()[0], plain.bytes()[size - 1]), (7, 7));
                        assert_eq!(cipher.bytes().len(), size + 16);
                        drop(output);
                    });
                    let mut all = Box::pin(futures::future::join_all(operations));
                    futures::executor::block_on(futures::future::poll_fn(|cx| {
                        client.register_driver(cx.waker());
                        client.poll_budgeted(8).unwrap();
                        std::future::Future::poll(all.as_mut(), cx)
                    }));
                }
                client.close_submissions().unwrap();
                thread.join().unwrap();
                assert_eq!(client.outstanding(), 0);
                assert!(client.executor.is_empty());
                assert_eq!(admission.used(ResourceClass::Plaintext), 0);
                assert_eq!(admission.used(ResourceClass::Ciphertext), 0);
                let events = measurement_events(decrypt);
                for (event, expected) in events.into_iter().zip([
                    iterations as u64,
                    iterations as u64,
                    0,
                    (iterations * size) as u64,
                    iterations as u64,
                    metrics.count(events[5]),
                    iterations as u64,
                    metrics.count(events[7]),
                ]) {
                    assert_eq!(metrics.count(event), expected);
                }
                if !env.ctx.is_simulated() {
                    assert!(metrics.count(events[5]) > 0);
                    assert!(metrics.count(events[7]) > 0);
                }
            }

            #[test]
            fn attribution_preserves_client_cleanup_and_dst() {
                let clock = racer_io::SimClock::new(73);
                let env = racer_io::Env::new(racer_io::Driver::Uring, clock.ctx(0));
                for decrypt in [false, true] {
                    accounting_sample(&env, 63, decrypt, 16);
                }
            }

            #[test]
            fn decrypt_submission_rejection_is_not_an_executed_failure() {
                use std::time::Duration;
                let clock = racer_io::SimClock::new(849);
                let sim_env = clock.ctx(0);
                let env = racer_io::Env::new(racer_io::Driver::Uring, sim_env.clone());
                let sim_ctx = sim_env.clone();
                for closed in [false, true] {
                    let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
                        crate::test_support::cluster::config(false).limits,
                    )));
                    let keys = keyring(&env);
                    let cache = CacheId("00000000-0000-4000-8000-000000000003".into());
                    let lease = || keys.active(&cache, KeyPurpose::Page).unwrap();
                    let scope = RequestScope::on(
                        &sim_ctx.clock,
                        RequestId([7; 16]),
                        env.ctx.now() + Duration::from_secs(10),
                    )
                    .unwrap();
                    let data =
                        measurement_input(&env, &admission, &cache, lease(), &scope, true, false);
                    let (io, mut engine) = pair(WorkerId(0), 0, NonZeroUsize::new(1).unwrap());
                    let client = CryptoClient::new(io);
                    let metrics = Metrics::default();
                    let failures = crate::telemetry::Failures::default();
                    client.set_metrics(metrics.clone());
                    client.set_failure_observer(failures.observer(WorkerId(0)));
                    if closed {
                        client.close_submissions().unwrap();
                    } else {
                        scope.cancel().unwrap();
                    }
                    let mut future = client.execute(data, lease(), &scope);
                    let mut cx = Context::from_waker(futures::task::noop_waker_ref());
                    assert!(matches!(future.as_mut().poll(&mut cx), Poll::Ready(Err(_))));
                    assert!(!matches!(
                        engine.poll_job(&mut cx),
                        Poll::Ready(Ok(Some(_)))
                    ));
                    client.poll_budgeted(1).unwrap();
                    assert_eq!(client.outstanding(), 0);
                    assert_eq!(metrics.count(CryptoDecryptStarted), 0);
                    for reason in crate::telemetry::DecryptReason::ALL {
                        assert_eq!(metrics.count(reason.event()), 0);
                    }
                    let mut text = String::new();
                    failures.write_decrypt(&mut text).unwrap();
                    assert!(text.contains("total=0 retained=0"));
                }
            }

            #[test]
            fn measurements_account_once_at_reap_even_for_cancel_and_abandon() {
                use std::time::Duration;
                let clock = racer_io::SimClock::new(42);
                let env = racer_io::Env::new(racer_io::Driver::Uring, clock.ctx(0));
                let admission = std::rc::Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
                    crate::test_support::cluster::config(false).limits,
                )));
                let keys = keyring(&env);
                for decrypt in [false, true] {
                    for mode in [
                        "success",
                        "failure",
                        "cancel",
                        "abandon",
                        "aead",
                        "malformed",
                        "short_body",
                        "abandon_aead",
                        "deadline",
                        "missing_key",
                        "invalid_configuration",
                        "late_cancel",
                        "failure_late_cancel",
                        "no_metrics",
                    ] {
                        if !decrypt
                            && matches!(
                                mode,
                                "aead"
                                    | "malformed"
                                    | "short_body"
                                    | "abandon_aead"
                                    | "deadline"
                                    | "missing_key"
                                    | "invalid_configuration"
                                    | "late_cancel"
                                    | "failure_late_cancel"
                                    | "no_metrics"
                            )
                        {
                            continue;
                        }
                        let (io, mut engine) = pair(WorkerId(0), 0, NonZeroUsize::new(1).unwrap());
                        let client = CryptoClient::new(io);
                        let metrics = Metrics::default();
                        if mode != "no_metrics" {
                            client.set_metrics(metrics.clone());
                        }
                        let failures =
                            crate::telemetry::Failures::with_clock(env.ctx.clock.clone());
                        client.set_failure_observer(failures.observer(WorkerId(0)));
                        let scope = RequestScope::on(
                            &env.ctx.clock,
                            crate::model::RequestId([0; 16]),
                            env.ctx.now() + Duration::from_secs(10),
                        )
                        .unwrap();
                        let cache = racer_wire::control::CacheId(
                            "00000000-0000-4000-8000-000000000003".into(),
                        );
                        let lease = || {
                            keys.active(&cache, racer_crypto::identity::KeyPurpose::Page)
                                .unwrap()
                        };
                        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
                        let mut data = measurement_input(
                            &env,
                            &admission,
                            &cache,
                            lease(),
                            &scope,
                            decrypt,
                            matches!(
                                mode,
                                "failure"
                                    | "aead"
                                    | "abandon_aead"
                                    | "failure_late_cancel"
                                    | "no_metrics"
                            ),
                        );
                        if let CryptoInput::Decrypt {
                            ciphertext,
                            plaintext,
                        } = &mut data
                        {
                            if mode == "missing_key" {
                                Arc::get_mut(&mut ciphertext.inner).unwrap().envelope.key_id =
                                    KeyId([99; 16]);
                            }
                            if mode == "invalid_configuration" {
                                // Storage refuses non-plaintext charges, so
                                // configure a plaintext charge for another cache.
                                let wrong = admission
                                    .reserve(
                                        Some(&CacheId("other".into())),
                                        ResourceClass::Plaintext,
                                        page_alloc::buf::GRANULE,
                                    )
                                    .unwrap();
                                assert!(
                                    plaintext
                                        .replace_charge(crate::memory::PlaintextCharge(wrong))
                                        .is_ok()
                                );
                            }
                            if mode == "malformed" {
                                Arc::get_mut(&mut ciphertext.inner)
                                    .unwrap()
                                    .envelope
                                    .ciphertext_length += 1;
                            }
                            if mode == "short_body" {
                                // A valid descriptor with a mismatched body is malformed,
                                // not an authentication rejection from the primitive.
                                let inner = Arc::get_mut(&mut ciphertext.inner).unwrap();
                                inner.fixture_pop();
                            }
                        }
                        // Admission delay must not leak into residence.
                        clock.advance(Duration::from_millis(100));
                        let mut future = client.execute(data, lease(), &scope);
                        assert!(future.as_mut().poll(&mut cx).is_pending());
                        if mode == "cancel" {
                            scope.cancel().unwrap();
                        }
                        if mode == "deadline" {
                            clock.advance(Duration::from_secs(11));
                        }
                        clock.advance(Duration::from_millis(3));
                        let Poll::Ready(Ok(Some(job))) = engine.poll_job(&mut cx) else {
                            panic!("job")
                        };
                        let expected_page = match &job.input {
                            CryptoInput::Decrypt { ciphertext, .. } => {
                                Some(ciphertext.envelope().page.number.0)
                            }
                            _ => None,
                        };
                        let mut completion =
                            crate::security::PageCryptoEngine::process(job, &env.ctx);
                        let engine_ms = completion
                            .permit
                            .measurement
                            .failure
                            .as_ref()
                            .map(|f| f.engine_ms);
                        let expected_error = match mode {
                            "success" | "abandon" | "late_cancel" => None,
                            "cancel" => Some(Error::Canceled),
                            "deadline" => Some(Error::DeadlineExceeded),
                            "missing_key" => Some(Error::MissingKey),
                            "invalid_configuration" => Some(Error::InvalidConfiguration),
                            _ if !decrypt => Some(Error::MissingKey),
                            _ => Some(Error::CorruptRecord),
                        };
                        if decrypt {
                            let facts = completion.decrypt_failure(crate::telemetry::unix_millis(
                                env.ctx.clock.clone().wall_now(),
                            ));
                            assert_eq!(facts.map(|f| f.error), expected_error, "{mode}");
                            if let Some(f) = facts {
                                assert_eq!(f.request, Some(scope.request));
                                assert_eq!(f.page, expected_page);
                                assert_eq!(f.id, completion.id());
                                assert_eq!(
                                    f.scope_failure,
                                    match mode {
                                        "cancel" => crate::telemetry::DecryptScopeFailure::Entry(
                                            Error::Canceled
                                        ),
                                        "deadline" => crate::telemetry::DecryptScopeFailure::Entry(
                                            Error::DeadlineExceeded
                                        ),
                                        _ => crate::telemetry::DecryptScopeFailure::Unknown,
                                    }
                                );
                            }
                            let execution = completion.permit.measurement.execution_ns.take();
                            assert!(
                                completion
                                    .decrypt_failure(crate::telemetry::unix_millis(
                                        env.ctx.clock.clone().wall_now()
                                    ))
                                    .is_none()
                            );
                            completion.permit.measurement.execution_ns = execution;
                        }
                        if matches!(mode, "late_cancel" | "failure_late_cancel") {
                            clock.advance(Duration::from_millis(1));
                            scope.cancel().unwrap();
                        }
                        // The engine uses virtual time (zero cost in DST). Explicitly
                        // advance a measured interval to exercise the exact sum separately.
                        assert_eq!(completion.permit.measurement.execution_ns, Some(0));
                        let start = env.ctx.now();
                        clock.advance(Duration::from_millis(2));
                        completion.permit.executed(env.ctx.now(), start);
                        let (_, mut wrong) = pair(WorkerId(1), 0, NonZeroUsize::new(1).unwrap());
                        completion = wrong.complete(completion).err().unwrap().command;
                        assert!(engine.complete(completion).is_ok());
                        let events = measurement_events(decrypt);
                        assert_eq!(metrics.count(events[0]), 0);
                        assert_eq!(metrics.count(CryptoDecryptAeadRejected), 0);
                        let mut before_reap = String::new();
                        failures.write_decrypt(&mut before_reap).unwrap();
                        assert!(before_reap.contains("total=0 retained=0"));
                        if matches!(mode, "abandon" | "abandon_aead") {
                            drop(future);
                        } else {
                            client.poll_budgeted(1).unwrap();
                            match future.as_mut().poll(&mut cx) {
                                Poll::Ready(Ok(_)) => assert_eq!(mode, "success"),
                                Poll::Ready(Err(error)) => assert_eq!(
                                    error,
                                    if matches!(
                                        mode,
                                        "cancel" | "late_cancel" | "failure_late_cancel"
                                    ) {
                                        Error::Canceled
                                    } else {
                                        expected_error.unwrap()
                                    }
                                ),
                                Poll::Pending => panic!("completion not returned"),
                            }
                        }
                        client.poll_budgeted(1).unwrap();
                        client.poll_budgeted(1).unwrap();
                        let mut records = String::new();
                        failures.write_decrypt(&mut records).unwrap();
                        let failed = decrypt && expected_error.is_some();
                        assert_eq!(records.lines().count(), 1 + usize::from(failed), "{mode}");
                        if failed {
                            assert!(
                                records.contains(&format!("error={:?}", expected_error.unwrap())),
                                "{mode} {records}"
                            );
                            assert!(records.contains("scope_at_reap=unknown"));
                            assert!(records.contains("worker=0 crypto=0:1"));
                            assert!(records.contains(&format!(
                                "engine_failure_observed_ms={}",
                                engine_ms.unwrap()
                            )));
                            let reap_ms =
                                crate::telemetry::unix_millis(env.ctx.clock.clone().wall_now());
                            assert!(records.contains(&format!("reap_ms={reap_ms} ")));
                            assert!(reap_ms > engine_ms.unwrap());
                            let reason = match mode {
                                "cancel" => "cancelled",
                                "deadline" => "deadline_exceeded",
                                "missing_key" => "missing_key",
                                "invalid_configuration" => "invalid_configuration",
                                "malformed" | "short_body" => "corrupt_unclassified",
                                _ => "corrupt_aead",
                            };
                            assert!(
                                records.contains(&format!("reason={reason} ")),
                                "{mode} {records}"
                            );
                        }
                        if mode == "no_metrics" {
                            assert_eq!(metrics.count(CryptoDecryptFailure), 0);
                            assert_eq!(client.outstanding(), 0);
                            continue;
                        }
                        let reason_sum: u64 = crate::telemetry::DecryptReason::ALL
                            .iter()
                            .map(|r| metrics.count(r.event()))
                            .sum();
                        assert_eq!(reason_sum, metrics.count(CryptoDecryptFailure), "{mode}");
                        let success = u64::from(expected_error.is_none());
                        for (event, expected) in events.into_iter().zip([
                            1,
                            success,
                            1 - success,
                            success,
                            1,
                            2_000_000,
                            1,
                            if mode == "deadline" {
                                11_003_000_000
                            } else {
                                3_000_000
                            },
                        ]) {
                            assert_eq!(metrics.count(event), expected, "{mode} {event:?}");
                        }
                        assert_eq!(client.outstanding(), 0);
                        // Every corrupt decrypt input is an AEAD rejection.
                        let rejected = decrypt
                            && matches!(
                                mode,
                                "aead" | "abandon_aead" | "failure" | "failure_late_cancel"
                            );
                        assert_eq!(
                            metrics.count(CryptoDecryptAeadRejected),
                            u64::from(rejected),
                            "{mode}"
                        );
                        let mut records = String::new();
                        failures.write_aead(&mut records).unwrap();
                        assert_eq!(records.lines().count(), 1 + usize::from(rejected), "{mode}");
                        assert!(records.starts_with(if rejected {
                            "total=1 retained=1"
                        } else {
                            "total=0 retained=0"
                        }));
                        if rejected {
                            assert!(records.contains(" tag="));
                        }
                    }
                }
            }

            #[test]
            fn stored_tag_check_accepts_sealed_pages_and_rejects_every_tamper() {
                use crate::security::PageCryptoEngine;
                let env = racer_io::Env::host();
                let admission = std::rc::Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
                    crate::test_support::cluster::config(false).limits,
                )));
                let keys = keyring(&env);
                let cache =
                    racer_wire::control::CacheId("00000000-0000-4000-8000-000000000003".into());
                let lease = || {
                    keys.active(&cache, racer_crypto::identity::KeyPurpose::Page)
                        .unwrap()
                };
                let scope = RequestScope::host(
                    crate::model::RequestId([7; 16]),
                    racer_io::Clock::host().now() + Duration::from_secs(10),
                )
                .unwrap();
                let sealed = || {
                    let mut cx = Context::from_waker(futures::task::noop_waker_ref());
                    let (setup, _engine) = pair(WorkerId(0), 0, NonZeroUsize::new(1).unwrap());
                    let Poll::Ready(Ok(permit)) = setup.poll_reserve(
                        &mut cx,
                        CryptoId {
                            worker: WorkerId(0),
                            generation: 0,
                            sequence: 1,
                        },
                    ) else {
                        panic!("permit")
                    };
                    let completion = PageCryptoEngine::process(
                        permit.job(input(&admission), lease(), scope.clone()),
                        &racer_io::WorkerCtx::host(),
                    );
                    let CryptoOutcome::Completed(CryptoOutput::Encrypted(_, ciphertext)) =
                        completion.outcome
                    else {
                        panic!("encrypted")
                    };
                    ciphertext
                };
                let verify =
                    |page: &CiphertextPage| super::super::verify_stored_tag(&lease(), page);
                assert_eq!(verify(&sealed()), Ok(()));
                for (case, expected) in [
                    ("body", Error::CorruptRecord),
                    ("tag", Error::CorruptRecord),
                    ("nonce", Error::CorruptRecord),
                    ("page", Error::CorruptRecord),
                    ("short", Error::CorruptRecord),
                    ("key", Error::MissingKey),
                ] {
                    let mut page = sealed();
                    let inner = Arc::get_mut(&mut page.inner).unwrap();
                    let last = inner.fixture_bytes_mut().len() - 1;
                    match case {
                        "body" => inner.fixture_bytes_mut()[0] ^= 1,
                        "tag" => inner.fixture_bytes_mut()[last] ^= 1,
                        "nonce" => inner.envelope.nonce.0[0] ^= 1,
                        "page" => inner.envelope.page.number.0 += 1,
                        "short" => {
                            inner.fixture_pop();
                        }
                        _ => inner.envelope.key_id = KeyId([99; 16]),
                    }
                    assert_eq!(verify(&page), Err(expected), "{case}");
                }
            }

            #[test]
            fn send_tag_verifies_body_and_holds_owner_through_abandoned_reap() {
                use crate::security::PageCryptoEngine;
                use crate::telemetry::Pair;
                use crate::telemetry::Samples;
                let env = racer_io::Env::host();
                let admission = std::rc::Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
                    crate::test_support::cluster::config(false).limits,
                )));
                let keys = keyring(&env);
                let cache =
                    racer_wire::control::CacheId("00000000-0000-4000-8000-000000000003".into());
                let lease = || {
                    keys.active(&cache, racer_crypto::identity::KeyPurpose::Page)
                        .unwrap()
                };
                let scope = RequestScope::host(
                    crate::model::RequestId([7; 16]),
                    racer_io::Clock::host().now() + Duration::from_secs(10),
                )
                .unwrap();
                let mut cx = Context::from_waker(futures::task::noop_waker_ref());
                let (setup, _engine) = pair(WorkerId(0), 0, NonZeroUsize::new(1).unwrap());
                let Poll::Ready(Ok(permit)) = setup.poll_reserve(
                    &mut cx,
                    CryptoId {
                        worker: WorkerId(0),
                        generation: 0,
                        sequence: 1,
                    },
                ) else {
                    panic!("permit")
                };
                let completion = PageCryptoEngine::process(
                    permit.job(input(&admission), lease(), scope.clone()),
                    &racer_io::WorkerCtx::host(),
                );
                let CryptoOutcome::Completed(CryptoOutput::Encrypted(plain, ciphertext)) =
                    completion.outcome
                else {
                    panic!("encrypted")
                };
                drop(plain);
                let stored = &ciphertext.bytes()[ciphertext.bytes().len() - TAG_LEN..];
                let expected: String = stored.iter().map(|b| format!("{b:02x}")).collect();
                let retained = ciphertext.clone();
                let samples = Samples::default();
                let filter = Pair::parse(
                    "8816d91d-e896-49bf-ba8a-da97ede93818,11111111-1111-4111-8111-111111111111",
                )
                .unwrap();
                let (ticket, sample) = samples
                    .begin(
                        &filter,
                        &filter.sender,
                        &filter.receiver,
                        env.ctx.clock.clone().now(),
                    )
                    .unwrap();
                ticket.finish(true);
                drop(ticket);
                let (io, mut engine) = pair(WorkerId(0), 1, NonZeroUsize::new(1).unwrap());
                let client = CryptoClient::new(io);
                let mut future = client.execute_sample(
                    CryptoInput::VerifyTag { ciphertext },
                    lease(),
                    &scope,
                    Some(sample),
                );
                assert!(future.as_mut().poll(&mut cx).is_pending());
                drop(future);
                let Poll::Ready(Ok(Some(job))) = engine.poll_job(&mut cx) else {
                    panic!("job")
                };
                let completion = PageCryptoEngine::process(job, &racer_io::WorkerCtx::host());
                // The abandoned job's ciphertext owner lives until completion is reaped.
                assert_eq!(Arc::strong_count(&retained.inner), 2);
                assert!(engine.complete(completion).is_ok());
                let mut text = String::new();
                samples.write(&mut text).unwrap();
                assert!(text.contains("busy=1"));
                assert!(text.contains("status=pending"));
                client.poll_budgeted(1).unwrap();
                client.poll_budgeted(1).unwrap();
                text.clear();
                samples.write(&mut text).unwrap();
                assert!(text.contains("busy=0"));
                assert!(text.contains("send=completed status=verified"));
                assert!(text.contains(&format!(" tag={expected}")));
                assert_eq!(text.lines().count(), 2);
                assert_eq!(client.outstanding(), 0);
            }

            #[test]
            fn send_tag_mismatch_cancel_missing_key_and_capacity_are_diagnostic_only() {
                use crate::security::PageCrypto;
                use crate::security::PageCryptoEngine;
                use crate::telemetry::Pair;
                use crate::telemetry::Samples;
                let env = racer_io::Env::host();
                let admission = std::rc::Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
                    crate::test_support::cluster::config(false).limits,
                )));
                let keys = std::rc::Rc::new(keyring(&env));
                let filter = Pair::parse(
                    "8816d91d-e896-49bf-ba8a-da97ede93818,11111111-1111-4111-8111-111111111111",
                )
                .unwrap();
                for mode in ["mismatch", "cancel", "missing", "capacity"] {
                    let mut page = crate::memory::tests::bundle_for(
                        &admission,
                        crate::model::VersionMetadata {
                            content_type: None,
                            version: crate::model::ObjectVersion {
                                object: crate::model::ObjectId {
                                    cache: racer_wire::control::CacheId(
                                        "00000000-0000-4000-8000-000000000003".into(),
                                    ),
                                    key: crate::model::CacheKey([3; 32]),
                                },
                                etag: crate::model::StrongEtag::test_value("send-tag"),
                            },
                            length: 3,
                        },
                    )
                    .ciphertext;
                    let inner = Arc::get_mut(&mut page.inner).unwrap();
                    inner.envelope.page.version.object.cache =
                        racer_wire::control::CacheId("00000000-0000-4000-8000-000000000003".into());
                    if mode == "mismatch" {
                        // Flip a body byte so the stored tag no longer matches.
                        inner.fixture_bytes_mut()[0] ^= 1;
                    }
                    if mode == "missing" {
                        // The fixture keyring installs [1;16], also the bundle's default.
                        inner.envelope.key_id = racer_wire::control::KeyId([99; 16]);
                    }
                    let cache = page.envelope().page.version.object.cache.clone();
                    let lease = keys
                        .active(&cache, racer_crypto::identity::KeyPurpose::Page)
                        .unwrap();
                    let scope = RequestScope::host(
                        crate::model::RequestId([7; 16]),
                        racer_io::Clock::host().now() + Duration::from_secs(10),
                    )
                    .unwrap();
                    let (io, mut engine) = pair(WorkerId(0), 1, NonZeroUsize::new(1).unwrap());
                    let client = std::rc::Rc::new(CryptoClient::new(io));
                    let samples = Samples::default();
                    let (ticket, sample) = samples
                        .begin(
                            &filter,
                            &filter.sender,
                            &filter.receiver,
                            env.ctx.clock.clone().now(),
                        )
                        .unwrap();
                    ticket.finish(true);
                    let mut cx = Context::from_waker(futures::task::noop_waker_ref());
                    if mode == "missing" {
                        let crypto = PageCrypto::new(
                            keys.clone(),
                            client.clone(),
                            crate::memory::fixture_buffer_pool(),
                        );
                        let mut future = Box::pin(crypto.sample_send(page, &scope, sample));
                        assert!(
                            future.as_mut().poll(&mut cx).is_ready(),
                            "missing-key work must not enqueue"
                        );
                    } else {
                        let held = if mode == "capacity" {
                            let Poll::Ready(Ok(permit)) = client.port.poll_reserve(
                                &mut cx,
                                CryptoId {
                                    worker: WorkerId(0),
                                    generation: 1,
                                    sequence: 0,
                                },
                            ) else {
                                panic!("permit")
                            };
                            Some(permit)
                        } else {
                            None
                        };
                        let mut future = client.execute_sample(
                            CryptoInput::VerifyTag { ciphertext: page },
                            lease,
                            &scope,
                            Some(sample),
                        );
                        assert!(future.as_mut().poll(&mut cx).is_pending());
                        if mode == "capacity" {
                            scope.cancel().unwrap();
                            assert!(matches!(
                                future.as_mut().poll(&mut cx),
                                Poll::Ready(Err(Error::Canceled))
                            ));
                            drop(future);
                            drop(held);
                        } else {
                            if mode == "cancel" {
                                scope.cancel().unwrap();
                            }
                            let Poll::Ready(Ok(Some(job))) = engine.poll_job(&mut cx) else {
                                panic!("job")
                            };
                            let completion =
                                PageCryptoEngine::process(job, &racer_io::WorkerCtx::host());
                            assert!(engine.complete(completion).is_ok());
                            client.poll_budgeted(1).unwrap();
                            assert!(future.as_mut().poll(&mut cx).is_ready());
                            drop(future);
                        }
                    }
                    let mut text = String::new();
                    samples.write(&mut text).unwrap();
                    assert!(text.contains("busy=0"), "{mode}: {text}");
                    assert!(text.contains("send=completed"));
                    assert!(
                        text.contains(if mode == "mismatch" {
                            "status=mismatch"
                        } else {
                            "status=unavailable"
                        }),
                        "{mode}: {text}"
                    );
                    if mode == "mismatch" {
                        assert!(text.contains(" tag="));
                    }
                    if mode == "missing" {
                        assert!(text.contains("MissingKey"));
                    }
                }
            }

            #[test]
            fn shared_worker_encrypt_queue_measurements() {
                shared_worker_queue_measurements(false);
            }

            #[test]
            fn shared_worker_decrypt_queue_measurements() {
                shared_worker_queue_measurements(true);
            }

            fn shared_worker_queue_measurements(decrypt: bool) {
                use crate::security::PageCryptoEngine;
                use std::time::Duration;

                let clock = racer_io::SimClock::new(43);
                let env = racer_io::Env::new(racer_io::Driver::Uring, clock.ctx(0));
                let admission = std::rc::Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
                    crate::test_support::cluster::config(false).limits,
                )));
                let keys = keyring(&env);
                let cache =
                    racer_wire::control::CacheId("00000000-0000-4000-8000-000000000003".into());
                let lease = || {
                    keys.active(&cache, racer_crypto::identity::KeyPurpose::Page)
                        .unwrap()
                };
                let events = measurement_events(decrypt);

                for mode in ["success", "failure", "cancel", "abandon"] {
                    let mut cx = Context::from_waker(futures::task::noop_waker_ref());
                    let scopes = [0, 1].map(|id| {
                        RequestScope::on(
                            &env.ctx.clock,
                            crate::model::RequestId([id; 16]),
                            env.ctx.now() + Duration::from_secs(10),
                        )
                        .unwrap()
                    });

                    let (other_io, mut other_engine) =
                        pair(WorkerId(0), 0, NonZeroUsize::new(1).unwrap());
                    let (waiting_io, mut waiting_engine) =
                        pair(WorkerId(1), 0, NonZeroUsize::new(1).unwrap());
                    // Occupy capacity without submitting: the target really parks before
                    // admission, rather than merely being created after a clock advance.
                    let Poll::Ready(Ok(blocker)) = waiting_io.poll_reserve(
                        &mut cx,
                        CryptoId {
                            worker: WorkerId(1),
                            generation: 0,
                            sequence: 0,
                        },
                    ) else {
                        panic!("capacity blocker")
                    };
                    let other = CryptoClient::new(other_io);
                    let waiting = CryptoClient::new(waiting_io);
                    let other_metrics = Metrics::default();
                    let waiting_metrics = Metrics::default();
                    other.set_metrics(other_metrics.clone());
                    waiting.set_metrics(waiting_metrics.clone());
                    let mut future = Some(waiting.execute(
                        measurement_input(
                            &env,
                            &admission,
                            &cache,
                            lease(),
                            &scopes[1],
                            decrypt,
                            mode == "failure",
                        ),
                        lease(),
                        &scopes[1],
                    ));
                    assert!(future.as_mut().unwrap().as_mut().poll(&mut cx).is_pending());
                    assert_eq!(waiting.executor.waiter_counts(), (1, 0));
                    clock.advance(Duration::from_millis(100));
                    assert!(future.as_mut().unwrap().as_mut().poll(&mut cx).is_pending());
                    assert!(waiting_engine.poll_job(&mut cx).is_pending());
                    drop(blocker);
                    assert!(future.as_mut().unwrap().as_mut().poll(&mut cx).is_pending());
                    assert_eq!(waiting.executor.waiter_counts(), (0, 1));

                    let mut other_future = other.execute(
                        measurement_input(
                            &env,
                            &admission,
                            &cache,
                            lease(),
                            &scopes[0],
                            decrypt,
                            false,
                        ),
                        lease(),
                        &scopes[0],
                    );
                    assert!(other_future.as_mut().poll(&mut cx).is_pending());
                    if mode == "cancel" {
                        scopes[1].cancel().unwrap();
                        assert!(future.as_mut().unwrap().as_mut().poll(&mut cx).is_pending());
                    } else if mode == "abandon" {
                        drop(future.take());
                    }

                    // One execution service thread, manually interleaved: service the
                    // other shard for 7ms before dequeuing the already-submitted target.
                    // Real AEAD has zero virtual cost; set its measured service interval
                    // explicitly, following the single-pair measurement test above.
                    for (engine, worker, service_ms) in [
                        (&mut other_engine, WorkerId(0), 7),
                        (&mut waiting_engine, WorkerId(1), 5),
                    ] {
                        let Poll::Ready(Ok(Some(job))) = engine.poll_job(&mut cx) else {
                            panic!("submitted job")
                        };
                        assert_eq!(job.id().worker, worker);
                        let mut completion = PageCryptoEngine::process(job, &env.ctx);
                        assert_eq!(completion.permit.measurement.execution_ns, Some(0));
                        let start = env.ctx.now();
                        clock.advance(Duration::from_millis(service_ms));
                        completion.permit.executed(env.ctx.now(), start);
                        assert!(engine.complete(completion).is_ok());
                    }
                    // Neither the target's own 5ms execution nor this 11ms delay before
                    // I/O reaping belongs in its submit-to-dequeue queue measurement.
                    clock.advance(Duration::from_millis(11));
                    for event in events {
                        assert_eq!(other_metrics.count(event), 0, "before reap {event:?}");
                        assert_eq!(waiting_metrics.count(event), 0, "before reap {event:?}");
                    }
                    other.poll_budgeted(1).unwrap();
                    for event in events {
                        assert_eq!(
                            waiting_metrics.count(event),
                            0,
                            "other shard reaped {event:?}"
                        );
                    }
                    waiting.poll_budgeted(1).unwrap();
                    assert!(matches!(
                        other_future.as_mut().poll(&mut cx),
                        Poll::Ready(Ok(_))
                    ));
                    if let Some(mut future) = future {
                        match (mode, future.as_mut().poll(&mut cx)) {
                            ("success", Poll::Ready(Ok(_)))
                            | ("failure", Poll::Ready(Err(_)))
                            | ("cancel", Poll::Ready(Err(Error::Canceled))) => {}
                            _ => panic!("unexpected {mode} result"),
                        }
                    }
                    assert_shared_measurements(
                        &other,
                        &waiting,
                        &other_metrics,
                        &waiting_metrics,
                        decrypt,
                        mode,
                    );
                }
            }

            #[test]
            fn duration_saturates_without_host_time_in_dst() {
                let clock = racer_io::SimClock::new(19);
                let env = racer_io::Env::new(racer_io::Driver::Uring, clock.ctx(0));
                let start = env.ctx.now();
                clock.advance(std::time::Duration::from_secs(u64::MAX / 1_000_000_000 + 1));
                assert_eq!(elapsed_ns(env.ctx.now(), start), u64::MAX);
            }

            fn measurement_events(decrypt: bool) -> [Event; 8] {
                if decrypt {
                    [
                        CryptoDecryptStarted,
                        CryptoDecryptSuccess,
                        CryptoDecryptFailure,
                        CryptoDecryptBytes,
                        CryptoDecryptExecutionCount,
                        CryptoDecryptExecutionNs,
                        CryptoDecryptQueueCount,
                        CryptoDecryptQueueNs,
                    ]
                } else {
                    [
                        CryptoEncryptStarted,
                        CryptoEncryptSuccess,
                        CryptoEncryptFailure,
                        CryptoEncryptBytes,
                        CryptoEncryptExecutionCount,
                        CryptoEncryptExecutionNs,
                        CryptoEncryptQueueCount,
                        CryptoEncryptQueueNs,
                    ]
                }
            }

            fn measurement_input(
                env: &racer_io::Env,
                admission: &Rc<flow_control::Quotas<AdmissionPolicy>>,
                cache: &CacheId,
                key: KeyLease,
                scope: &RequestScope,
                decrypt: bool,
                corrupt: bool,
            ) -> CryptoInput {
                let mut data = input(admission);
                if decrypt {
                    let (setup, _setup_engine) =
                        pair(WorkerId(2), 0, NonZeroUsize::new(1).unwrap());
                    let mut cx = Context::from_waker(futures::task::noop_waker_ref());
                    let Poll::Ready(Ok(permit)) = setup.poll_reserve(
                        &mut cx,
                        CryptoId {
                            worker: WorkerId(2),
                            generation: 0,
                            sequence: 0,
                        },
                    ) else {
                        panic!("setup permit")
                    };
                    let result =
                        PageCryptoEngine::process(permit.job(data, key, scope.clone()), &env.ctx);
                    let CryptoOutcome::Completed(CryptoOutput::Encrypted(plain, mut ciphertext)) =
                        result.outcome
                    else {
                        panic!("setup encryption")
                    };
                    drop(plain);
                    if corrupt {
                        Arc::get_mut(&mut ciphertext.inner)
                            .unwrap()
                            .fixture_bytes_mut()[0] ^= 1;
                    }
                    CryptoInput::Decrypt {
                        ciphertext,
                        plaintext: crate::memory::fixture_plaintext(
                            admission,
                            Some(cache),
                            &[0; 1],
                        ),
                    }
                } else {
                    if corrupt && let CryptoInput::Encrypt { page, .. } = &mut data {
                        page.version.object.cache.0 = "wrong".into();
                    }
                    data
                }
            }

            fn assert_shared_measurements(
                other: &CryptoClient,
                waiting: &CryptoClient,
                other_metrics: &Metrics,
                waiting_metrics: &Metrics,
                decrypt: bool,
                mode: &str,
            ) {
                let events = measurement_events(decrypt);
                let opposite_queue = if decrypt {
                    [CryptoEncryptQueueCount, CryptoEncryptQueueNs]
                } else {
                    [CryptoDecryptQueueCount, CryptoDecryptQueueNs]
                };
                let success = u64::from(mode == "success" || mode == "abandon");
                // Repeated drains must not duplicate either shard's observations,
                // even when delivery was canceled or abandoned before execution.
                for _ in 0..3 {
                    other.poll_budgeted(1).unwrap();
                    waiting.poll_budgeted(1).unwrap();
                    for ((event, other_expected), waiting_expected) in events
                        .into_iter()
                        .zip([1, 1, 0, 1, 1, 7_000_000, 1, 0])
                        .zip([1, success, 1 - success, success, 1, 5_000_000, 1, 7_000_000])
                    {
                        assert_eq!(
                            other_metrics.count(event),
                            other_expected,
                            "other {mode} {event:?}"
                        );
                        assert_eq!(
                            waiting_metrics.count(event),
                            waiting_expected,
                            "waiting {mode} {event:?}"
                        );
                    }
                    for event in opposite_queue {
                        assert_eq!(other_metrics.count(event), 0);
                        assert_eq!(waiting_metrics.count(event), 0);
                    }
                    assert_eq!(other.outstanding(), 0);
                    assert_eq!(waiting.outstanding(), 0);
                }
            }

            struct MeasurementInputs {
                admission: Rc<flow_control::Quotas<AdmissionPolicy>>,
                pool: BufferPool,
                page: PageId,
                source: Vec<u8>,
                descriptor: PageEnvelope,
                encrypted: Vec<u8>,
                size: usize,
            }

            impl MeasurementInputs {
                fn new(size: usize, operation: &str) -> Self {
                    let mut limits = crate::test_support::cluster::config(false).limits;
                    limits.plaintext_bytes = NonZeroUsize::new(512 * 1024 * 1024).unwrap();
                    limits.ciphertext_bytes = limits.plaintext_bytes;
                    let admission =
                        Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(limits)));
                    let pool = BufferPool::new(admission.clone());
                    let page = page();
                    let source = vec![7u8; size];
                    let descriptor = envelope(size);
                    let mut encrypted = vec![0; size + TAG_LEN];
                    racer_crypto::seal(
                        &crate::test_support::test_vector([7; 32]),
                        &descriptor.nonce.0,
                        &page_aad(&descriptor).unwrap(),
                        &source,
                        &mut encrypted,
                    )
                    .unwrap();
                    if operation == "bad_tag" {
                        encrypted[size] ^= 1;
                    }
                    Self {
                        admission,
                        pool,
                        page,
                        source,
                        descriptor,
                        encrypted,
                        size,
                    }
                }

                fn input(&self, operation: &str) -> CryptoInput {
                    let Self {
                        admission,
                        pool,
                        page,
                        source,
                        descriptor,
                        encrypted,
                        size,
                    } = self;
                    let size = *size;
                    let cache = &page.version.object.cache;
                    if operation == "encrypt" {
                        let mut plain = pool
                            .plaintext(
                                admission
                                    .reserve(Some(cache), ResourceClass::Plaintext, size)
                                    .unwrap(),
                                size,
                            )
                            .unwrap();
                        plain.bytes_mut().unwrap().copy_from_slice(source);
                        CryptoInput::Encrypt {
                            page_size: racer_wire::object::PageSize::DEFAULT,
                            page: page.clone(),
                            plaintext: plain,
                            ciphertext: crate::memory::fixture_encrypt_output(
                                admission,
                                admission
                                    .reserve(Some(cache), ResourceClass::Ciphertext, size + 16)
                                    .unwrap(),
                            ),
                        }
                    } else {
                        // Fresh received allocation state, as on disk/peer ingress.
                        let bytes = encrypted;
                        let ciphertext = pool
                            .ciphertext(
                                admission
                                    .reserve(Some(cache), ResourceClass::Ciphertext, bytes.len())
                                    .unwrap(),
                                descriptor.clone(),
                                bytes.clone(),
                            )
                            .unwrap();
                        CryptoInput::Decrypt {
                            ciphertext,
                            plaintext: crate::memory::fixture_plaintext(
                                admission,
                                Some(cache),
                                &vec![0; size],
                            ),
                        }
                    }
                }
            }
        }

        #[cfg(test)]
        mod channel_tests {
            #[cfg(test)]
            mod tests {
                use racer_io::Error;
                use racer_io::xthread::spsc::*;
                use std::task::Context;
                use std::task::Poll;

                #[test]
                fn adapter_maps_errors_without_losing_command_ownership() {
                    assert!(matches!(bounded::<u8>(0), Err(Error::InvalidConfiguration)));
                    let (sender, mut receiver) = bounded(1).unwrap();
                    assert!(sender.try_send(String::from("first")).is_ok());
                    let failure = sender.try_send(String::from("second")).err().unwrap();
                    assert_eq!(failure.error, Error::Overloaded);
                    assert_eq!(failure.command, "second");
                    assert_eq!(receiver.receive().unwrap().as_deref(), Some("first"));
                    drop(receiver);
                    let failure = sender.try_send(failure.command).err().unwrap();
                    assert_eq!(failure.error, Error::Unavailable);
                    assert_eq!(failure.command, "second");
                    assert_eq!(
                        sender
                            .poll_ready(&mut Context::from_waker(futures::task::noop_waker_ref())),
                        Poll::Ready(Err(Error::Unavailable))
                    );
                    assert!(sender.discard_closed());
                }
            }
        }
        #[cfg(test)]
        mod tests {
            use super::*;
            use crate::test_support::WakeCounter;

            struct Fixture {
                admission: std::rc::Rc<flow_control::Quotas<AdmissionPolicy>>,
                client: CryptoClient,
                engine: CryptoPort,
                scope: RequestScope,
            }

            impl Fixture {
                fn new(env: &racer_io::Env) -> Self {
                    let admission = std::rc::Rc::new(flow_control::Quotas::new(
                        AdmissionPolicy::new(crate::test_support::cluster::config(false).limits),
                    ));
                    let (io, engine) = pair(WorkerId(0), 0, NonZeroUsize::new(1).unwrap());
                    Self {
                        admission,
                        client: CryptoClient::new(io),
                        engine,
                        scope: RequestScope::on(
                            &env.ctx.clock,
                            crate::model::RequestId([0; 16]),
                            env.ctx.now() + std::time::Duration::from_secs(5),
                        )
                        .unwrap(),
                    }
                }
            }

            pub(super) fn input(
                admission: &std::rc::Rc<flow_control::Quotas<AdmissionPolicy>>,
            ) -> CryptoInput {
                use crate::admission::ResourceClass;
                use crate::memory::BufferPool;
                use crate::model::*;
                let cache = CacheId("00000000-0000-4000-8000-000000000003".into());
                CryptoInput::Encrypt {
                    page_size: racer_wire::object::PageSize::DEFAULT,
                    page: PageId {
                        version: ObjectVersion {
                            object: ObjectId {
                                cache: cache.clone(),
                                key: CacheKey([0; 32]),
                            },
                            etag: StrongEtag::test_value("v1"),
                        },
                        number: PageNumber(0),
                    },
                    plaintext: BufferPool::new(admission.clone())
                        .plaintext(
                            admission
                                .reserve(Some(&cache), ResourceClass::Plaintext, 1)
                                .unwrap(),
                            1,
                        )
                        .unwrap(),
                    ciphertext: crate::memory::fixture_encrypt_output(
                        admission,
                        admission
                            .reserve(Some(&cache), ResourceClass::Ciphertext, 17)
                            .unwrap(),
                    ),
                }
            }

            #[test]
            fn engine_loss_reclaims_queued_owners_and_unblocks_drain() {
                use crate::admission::ResourceClass;
                let env = racer_io::Env::host();
                let Fixture {
                    admission,
                    client,
                    engine,
                    scope,
                } = Fixture::new(&env);
                let mut future = client.execute(input(&admission), key(&env), &scope);
                let mut cx = Context::from_waker(futures::task::noop_waker_ref());
                assert!(future.as_mut().poll(&mut cx).is_pending());
                drop(engine);
                client.poll_budgeted(1).unwrap();
                assert_eq!(client.outstanding(), 0);
                assert_eq!(admission.used(ResourceClass::Plaintext), 0);
                assert!(matches!(future.as_mut().poll(&mut cx), Poll::Ready(Err(_))));
                assert!(client.drain(&scope).as_mut().poll(&mut cx).is_ready());
            }

            #[test]
            fn accepted_cancellation_cannot_return_before_completion_consumption() {
                use crate::admission::ResourceClass;
                let env = racer_io::Env::host();
                let Fixture {
                    admission,
                    client,
                    mut engine,
                    scope,
                } = Fixture::new(&env);
                let mut future = client.execute(input(&admission), key(&env), &scope);
                let mut cx = Context::from_waker(futures::task::noop_waker_ref());
                assert!(future.as_mut().poll(&mut cx).is_pending());
                scope.cancel().unwrap();
                for _ in 0..4 {
                    client.poll_budgeted(1).unwrap();
                    assert!(future.as_mut().poll(&mut cx).is_pending());
                }
                assert_eq!(client.outstanding(), 1);
                assert_eq!(admission.used(ResourceClass::Plaintext), 4096);
                let job = match engine.poll_job(&mut cx) {
                    Poll::Ready(Ok(Some(job))) => job,
                    _ => panic!("job"),
                };
                let completion =
                    crate::security::PageCryptoEngine::process(job, &racer_io::WorkerCtx::host());
                assert!(engine.complete(completion).is_ok());
                assert!(
                    future.as_mut().poll(&mut cx).is_pending(),
                    "queued completion is not consumed"
                );
                client.poll_budgeted(1).unwrap();
                assert!(matches!(
                    future.as_mut().poll(&mut cx),
                    Poll::Ready(Err(Error::Canceled))
                ));
                assert_eq!(client.outstanding(), 0);
                assert_eq!(admission.used(ResourceClass::Plaintext), 0);
            }

            #[test]
            fn accepted_deadline_expiry_waits_for_engine_completion() {
                let clock = racer_io::SimClock::new(91);
                let sim_env = clock.ctx(0);
                let env = racer_io::Env::new(racer_io::Driver::Uring, sim_env.clone());
                let sim_ctx = sim_env.clone();
                let Fixture {
                    admission,
                    client,
                    mut engine,
                    scope,
                } = Fixture::new(&env);
                let key = key(&env);
                let mut future = client.execute(input(&admission), key, &scope);
                let mut cx = Context::from_waker(futures::task::noop_waker_ref());
                assert!(future.as_mut().poll(&mut cx).is_pending());
                clock.advance(std::time::Duration::from_secs(5));
                assert!(future.as_mut().poll(&mut cx).is_pending());
                let job = match engine.poll_job(&mut cx) {
                    Poll::Ready(Ok(Some(job))) => job,
                    _ => panic!("job"),
                };
                let completion = crate::security::PageCryptoEngine::process(job, &sim_ctx.clone());
                assert!(engine.complete(completion).is_ok());
                client.poll_budgeted(1).unwrap();
                assert!(matches!(
                    future.as_mut().poll(&mut cx),
                    Poll::Ready(Err(Error::DeadlineExceeded))
                ));
                assert_eq!(client.outstanding(), 0);
            }

            #[test]
            fn drain_scope_cancellation_wakes_even_with_unconsumed_result() {
                use crate::model::RequestId;
                let env = racer_io::Env::host();
                let Fixture {
                    admission,
                    client,
                    mut engine,
                    scope,
                } = Fixture::new(&env);
                let mut future = client.execute(input(&admission), key(&env), &scope);
                let mut cx = Context::from_waker(futures::task::noop_waker_ref());
                assert!(future.as_mut().poll(&mut cx).is_pending());
                let job = match engine.poll_job(&mut cx) {
                    Poll::Ready(Ok(Some(job))) => job,
                    _ => panic!("job"),
                };
                let CryptoJob {
                    permit,
                    input,
                    key,
                    scope: _,
                } = job;
                assert!(
                    engine
                        .complete(CryptoCompletion {
                            permit,
                            outcome: CryptoOutcome::Failed {
                                input,
                                error: Error::Canceled
                            },
                            _key: key,
                        })
                        .is_ok()
                );
                client.poll_budgeted(1).unwrap();
                let drain_scope = RequestScope::host(RequestId([1; 16]), scope.deadline.0).unwrap();
                let count = Arc::new(WakeCounter::default());
                let waker = Waker::from(count.clone());
                let mut drain_cx = Context::from_waker(&waker);
                let mut drain = client.drain(&drain_scope);
                assert!(drain.as_mut().poll(&mut drain_cx).is_pending());
                drain_scope.cancel().unwrap();
                assert!(count.count() > 0);
                assert!(matches!(
                    drain.as_mut().poll(&mut drain_cx),
                    Poll::Ready(Ok(()))
                ));
                assert!(matches!(
                    future.as_mut().poll(&mut cx),
                    Poll::Ready(Err(Error::Canceled))
                ));
            }

            #[test]
            fn capacity_tracks_reserved_owners_and_rejects_reused_identity() {
                let (io, _engine) = pair(WorkerId(1), 4, NonZeroUsize::new(1).unwrap());
                let mut cx = Context::from_waker(futures::task::noop_waker_ref());
                let first = CryptoId {
                    worker: WorkerId(1),
                    generation: 4,
                    sequence: 1,
                };
                let permit = match io.poll_reserve(&mut cx, first) {
                    Poll::Ready(Ok(permit)) => permit,
                    _ => panic!("first permit"),
                };
                let second = CryptoId {
                    sequence: 2,
                    ..first
                };
                assert!(io.poll_reserve(&mut cx, second).is_pending());
                assert!(matches!(
                    io.poll_reserve(&mut cx, first),
                    Poll::Ready(Err(Error::StaleFlight))
                ));
                drop(permit);
                assert!(matches!(
                    io.poll_reserve(&mut cx, second),
                    Poll::Ready(Ok(_))
                ));
                io.close_submissions().unwrap();
                assert!(matches!(
                    io.poll_reserve(
                        &mut cx,
                        CryptoId {
                            sequence: 3,
                            ..first
                        }
                    ),
                    Poll::Ready(Err(Error::Unavailable))
                ));
            }

            #[test]
            fn wrong_pair_generation_never_debits_capacity() {
                let (io, _engine) = pair(WorkerId(1), 4, NonZeroUsize::new(1).unwrap());
                let mut cx = Context::from_waker(futures::task::noop_waker_ref());
                for (worker, generation) in [(WorkerId(2), 4), (WorkerId(1), 3)] {
                    assert!(matches!(
                        io.poll_reserve(
                            &mut cx,
                            CryptoId {
                                worker,
                                generation,
                                sequence: 1
                            }
                        ),
                        Poll::Ready(Err(Error::StaleFlight))
                    ));
                }
                assert_eq!(io.queue.outstanding(), 0);
            }

            #[test]
            fn invalid_queue_capacity_is_a_startup_error_not_a_panic() {
                assert!(matches!(
                    try_pair(WorkerId(0), 0, NonZeroUsize::new(usize::MAX).unwrap()),
                    Err(Error::InvalidConfiguration)
                ));
            }

            pub(super) fn key(env: &racer_io::Env) -> KeyLease {
                keyring(env)
                    .active(
                        &racer_wire::control::CacheId(
                            "00000000-0000-4000-8000-000000000003".into(),
                        ),
                        racer_crypto::identity::KeyPurpose::Page,
                    )
                    .unwrap()
            }

            pub(super) fn keyring(env: &racer_io::Env) -> racer_crypto::identity::Keyring {
                use racer_crypto::identity::KeyEpochs;
                use racer_crypto::identity::Keyring;
                use racer_wire::control::CacheId;
                use racer_wire::control::ClusterId;
                use racer_wire::control::NodeId;
                use racer_wire::control::*;
                let ca_key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
                let mut params = rcgen::CertificateParams::default();
                params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
                let ca = params.self_signed(&ca_key).unwrap();
                let keys = Keyring::new(
                    ClusterId("00000000-0000-4000-8000-000000000001".into()),
                    NodeId("00000000-0000-4000-8000-000000000002".into()),
                    Arc::new(KeyEpochs::with_clock(crate::enrollment::wall_clock(
                        &env.ctx.clock,
                    ))),
                );
                let cache = CacheId("00000000-0000-4000-8000-000000000003".into());
                keys.install(KeyringBundle {
                    schema_version: racer_wire::control::KEYRING_SCHEMA_VERSION,
                    cluster: ClusterId("00000000-0000-4000-8000-000000000001".into()),
                    generation: BundleGeneration(1),
                    peer_trust_roots: vec![ca.der().to_vec()],
                    cache_keys: vec![CacheEncryptionKey::new(
                        CacheKeyRef {
                            cache: cache.clone(),
                            id: crate::model::key_id_from_generation(1, 1).unwrap(),
                            purpose: CacheKeyPurpose::Page,
                        },
                        CacheKeyState::Active,
                        zeroize::Zeroizing::new([7; 32]),
                    )],
                })
                .unwrap();
                keys
            }

            #[test]
            fn abandoned_future_retains_buffers_key_and_permit_until_reaped() {
                use crate::admission::ResourceClass;
                use crate::memory::BufferPool;
                use crate::model::*;
                use std::rc::Rc;
                use std::time::Duration;
                use std::time::Instant;
                let env = racer_io::Env::host();
                let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
                    crate::test_support::cluster::config(false).limits,
                )));
                let cache = CacheId("cache".into());
                let pool = BufferPool::new(admission.clone());
                let plaintext = pool
                    .plaintext(
                        admission
                            .reserve(Some(&cache), ResourceClass::Plaintext, 3)
                            .unwrap(),
                        3,
                    )
                    .unwrap();
                let input = CryptoInput::Encrypt {
                    page_size: racer_wire::object::PageSize::DEFAULT,
                    page: PageId {
                        version: ObjectVersion {
                            object: ObjectId {
                                cache: cache.clone(),
                                key: CacheKey([0; 32]),
                            },
                            etag: StrongEtag::test_value("v1"),
                        },
                        number: PageNumber(0),
                    },
                    plaintext,
                    ciphertext: crate::memory::fixture_encrypt_output(
                        &admission,
                        admission
                            .reserve(Some(&cache), ResourceClass::Ciphertext, 19)
                            .unwrap(),
                    ),
                };
                let (io, mut engine) = pair(WorkerId(0), 1, NonZeroUsize::new(1).unwrap());
                let client = CryptoClient::new(io);
                let scope =
                    RequestScope::host(RequestId([0; 16]), Instant::now() + Duration::from_secs(5))
                        .unwrap();
                let mut operation = client.execute(input, key(&env), &scope);
                let mut cx = Context::from_waker(futures::task::noop_waker_ref());
                struct Count(std::sync::atomic::AtomicUsize);
                impl std::task::Wake for Count {
                    fn wake(self: Arc<Self>) {
                        self.0.fetch_add(1, Ordering::Relaxed);
                    }
                }
                let count = Arc::new(Count(std::sync::atomic::AtomicUsize::new(0)));
                let driver = Waker::from(count.clone());
                client.register_driver(&driver);
                assert!(operation.as_mut().poll(&mut cx).is_pending());
                drop(operation);
                assert_eq!(client.outstanding(), 1);
                assert_eq!(admission.used(ResourceClass::Plaintext), 4096);
                let job = match engine.poll_job(&mut cx) {
                    Poll::Ready(Ok(Some(job))) => job,
                    _ => panic!("accepted job"),
                };
                let CryptoJob {
                    permit,
                    input,
                    key,
                    scope: _,
                } = job;
                assert!(
                    engine
                        .complete(CryptoCompletion {
                            permit,
                            outcome: CryptoOutcome::Failed {
                                input,
                                error: Error::Canceled
                            },
                            _key: key,
                        })
                        .is_ok()
                );
                assert_eq!(client.outstanding(), 1);
                assert_eq!(admission.used(ResourceClass::Plaintext), 4096);
                assert_eq!(count.0.load(Ordering::Relaxed), 1);
                client.poll_budgeted(1).unwrap();
                assert!(
                    count.0.load(Ordering::Relaxed) > 0,
                    "abandoned operation must not steal driver wake"
                );
                assert_eq!(client.outstanding(), 0);
                assert_eq!(admission.used(ResourceClass::Plaintext), 0);
                assert_eq!(admission.used(ResourceClass::Ciphertext), 0);
            }

            #[test]
            fn original_scope_failure_is_returned_without_submission() {
                use crate::admission::ResourceClass;
                use crate::memory::BufferPool;
                use crate::model::*;
                use std::rc::Rc;
                use std::time::Instant;
                let env = racer_io::Env::host();
                let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
                    crate::test_support::cluster::config(false).limits,
                )));
                let cache = CacheId("cache".into());
                let plaintext = BufferPool::new(admission.clone())
                    .plaintext(
                        admission
                            .reserve(Some(&cache), ResourceClass::Plaintext, 1)
                            .unwrap(),
                        1,
                    )
                    .unwrap();
                let ciphertext = admission
                    .reserve(Some(&cache), ResourceClass::Ciphertext, 17)
                    .unwrap();
                let page = PageId {
                    version: ObjectVersion {
                        object: ObjectId {
                            cache,
                            key: CacheKey([0; 32]),
                        },
                        etag: StrongEtag::test_value("v1"),
                    },
                    number: PageNumber(0),
                };
                let (io, mut engine) = pair(WorkerId(0), 0, NonZeroUsize::new(1).unwrap());
                let client = CryptoClient::new(io);
                let scope = RequestScope::host(RequestId([0; 16]), Instant::now()).unwrap();
                let result = futures::executor::block_on(client.execute(
                    CryptoInput::Encrypt {
                        page_size: racer_wire::object::PageSize::DEFAULT,
                        page,
                        plaintext,
                        ciphertext: crate::memory::fixture_encrypt_output(&admission, ciphertext),
                    },
                    key(&env),
                    &scope,
                ));
                assert!(matches!(result, Err(Error::DeadlineExceeded)));
                assert_eq!(client.outstanding(), 0);
                assert_eq!(admission.used(ResourceClass::Plaintext), 0);
                assert!(
                    engine
                        .poll_job(&mut Context::from_waker(futures::task::noop_waker_ref()))
                        .is_pending()
                );
            }

            #[test]
            fn only_owned_messages_and_endpoints_cross_threads() {
                fn send<T: Send + 'static>() {}
                send::<CryptoInput>();
                send::<CryptoOutput>();
                send::<CryptoJob>();
                send::<CryptoCompletion>();
                send::<CryptoPermit>();
                send::<IoCryptoPort>();
                send::<CryptoPort>();
            }

            #[test]
            fn endpoints_enforce_pair_capacity_generation_and_close() {
                let (io, engine) = pair(WorkerId(7), 12, NonZeroUsize::new(3).unwrap());
                let mut cx = Context::from_waker(futures::task::noop_waker_ref());
                for (worker, generation) in [(WorkerId(8), 12), (WorkerId(7), 13)] {
                    assert!(matches!(
                        io.poll_reserve(
                            &mut cx,
                            CryptoId {
                                worker,
                                generation,
                                sequence: 0
                            }
                        ),
                        Poll::Ready(Err(Error::StaleFlight))
                    ));
                }
                let id = |sequence| CryptoId {
                    worker: WorkerId(7),
                    generation: 12,
                    sequence,
                };
                let mut permits = Vec::new();
                for sequence in 0..3 {
                    let Poll::Ready(Ok(permit)) = io.poll_reserve(&mut cx, id(sequence)) else {
                        panic!("available permit")
                    };
                    permits.push(permit);
                }
                assert!(io.poll_reserve(&mut cx, id(3)).is_pending());
                drop(permits.pop());
                assert!(matches!(
                    io.poll_reserve(&mut cx, id(3)),
                    Poll::Ready(Ok(_))
                ));
                drop(engine);
                assert!(matches!(
                    io.poll_reserve(&mut cx, id(4)),
                    Poll::Ready(Err(Error::Unavailable))
                ));
            }
        }
    }
    fn envelope() -> PageEnvelope {
        PageEnvelope {
            page_size: racer_wire::object::PageSize::DEFAULT,
            cipher: crate::model::PageCipher::Xaes256Gcm,
            page: PageId {
                version: ObjectVersion {
                    object: ObjectId {
                        cache: CacheId(crate::test_support::security::CACHE.into()),
                        key: CacheKey([3; 32]),
                    },
                    etag: StrongEtag::parse(b"\"v1\"").unwrap(),
                },
                number: PageNumber(7),
            },
            key_id: crate::model::key_id_from_generation(1, 1).unwrap(),
            nonce: Nonce(crate::test_support::test_vector([2; 24])),
            plaintext_length: 5,
            ciphertext_length: 21,
        }
    }
    #[test]
    fn scratch_page_aad_matches_canonical_bytes_and_survives_reentry() {
        let descriptor = envelope();
        let expected = page_aad(&descriptor).unwrap();
        let mut other = envelope();
        other.plaintext_length = 6;
        other.ciphertext_length = 22;
        let other_expected = page_aad(&other).unwrap();
        for _ in 0..2 {
            with_page_aad(&descriptor, |aad| {
                assert_eq!(aad, expected.as_slice());
                with_page_aad(&other, |inner| assert_eq!(inner, other_expected.as_slice()))
                    .unwrap();
                assert_eq!(aad, expected.as_slice());
            })
            .unwrap();
        }
        let mut malformed = envelope();
        malformed.ciphertext_length = 0;
        assert_eq!(
            with_page_aad(&malformed, |_| ()).is_err(),
            page_aad(&malformed).is_err()
        );
    }
    #[test]
    fn page_cipher_id_is_authenticated_in_aad() {
        let descriptor = envelope();
        let mut aad = page_aad(&descriptor).unwrap();
        let offset = b"racer/page/aead/v2\0".len();
        assert_eq!(&aad[offset..offset + 4], &1u32.to_be_bytes());
        let mut sealed = [0; 21];
        racer_crypto::seal(
            &crate::test_support::test_vector([7; 32]),
            &descriptor.nonce.0,
            &aad,
            b"hello",
            &mut sealed,
        )
        .unwrap();
        aad[offset + 3] ^= 1;
        let mut out = [0xa5; 5];
        assert!(
            racer_crypto::open(
                &crate::test_support::test_vector([7; 32]),
                &descriptor.nonce.0,
                &aad,
                &sealed,
                &mut out
            )
            .is_err()
        );
        assert_eq!(out, [0; 5]);
    }

    #[test]
    fn page_aad_is_domain_separated_and_binds_every_descriptor_field() {
        let original = envelope();
        let aad = page_aad(&original).unwrap();
        assert!(aad.starts_with(b"racer/page/aead/v2\0\0\0\0\x01\0\0\0\x24"));
        let mut bytes = vec![0; 5 + TAG_LEN];
        racer_crypto::seal(
            &crate::test_support::test_vector([7; 32]),
            &original.nonce.0,
            &aad,
            b"hello",
            &mut bytes,
        )
        .unwrap();
        for index in 0..9 {
            let mut changed = original.clone();
            match index {
                0 => {
                    changed.page.version.object.cache =
                        CacheId(crate::test_support::security::NODE.into())
                }
                1 => changed.page.version.object.key.0[0] ^= 1,
                2 => changed.page.version.etag = StrongEtag::parse(b"\"v2\"").unwrap(),
                3 => changed.page.number.0 += 1,
                4 => changed.key_id.0[0] ^= 1,
                5 => changed.nonce.0[0] ^= 1,
                6 => {
                    changed.plaintext_length += 1;
                    changed.ciphertext_length += 1;
                }
                // The same page number at another page size.
                7 => changed.page_size = racer_wire::object::PageSize::new(64 << 10).unwrap(),
                _ => changed.page.version.object.cache.0.replace_range(..1, "4"),
            }
            let mut tampered = vec![0; 5];
            assert!(
                racer_crypto::open(
                    &crate::test_support::test_vector([7; 32]),
                    &changed.nonce.0,
                    &page_aad(&changed).unwrap(),
                    &bytes,
                    &mut tampered
                )
                .is_err()
            );
        }
        let mut corrupted = bytes.clone();
        corrupted[0] ^= 1;
        let mut output = vec![0; 5];
        assert!(
            racer_crypto::open(
                &crate::test_support::test_vector([7; 32]),
                &original.nonce.0,
                &aad,
                &corrupted,
                &mut output
            )
            .is_err()
        );
        racer_crypto::open(
            &crate::test_support::test_vector([7; 32]),
            &original.nonce.0,
            &aad,
            &bytes,
            &mut output,
        )
        .unwrap();
        assert_eq!(output, b"hello");
        let mut malformed = original;
        malformed.ciphertext_length += 1;
        assert!(page_aad(&malformed).is_err());
    }
    #[test]
    fn libsodium_independent_known_answer() {
        // Independently generated with libsodium 1.0.18
        // crypto_aead_xchacha20poly1305_ietf_encrypt, not this Rust implementation.
        // Reproduce with aead_vectors.py.
        let mut descriptor = envelope();
        descriptor.key_id = KeyId([1; 16]); // Fixed key ID from aead_vectors.py, not installed.
        let mut bytes = vec![0; 5 + TAG_LEN];
        racer_crypto::seal_credentials(
            &crate::test_support::test_vector([7; 32]),
            &crate::test_support::test_vector([2; 24]),
            &page_aad(&descriptor).unwrap(),
            b"hello",
            &mut bytes,
        )
        .unwrap();
        assert_eq!(
            bytes,
            [
                0xb2, 0xd4, 0x6c, 0x90, 0xe7, 0xea, 0x51, 0xe0, 0x29, 0xb6, 0xe8, 0xd0, 0x20, 0x5d,
                0x5a, 0x40, 0x2d, 0x98, 0x29, 0x24, 0x88
            ]
        );
    }
    #[test]
    fn libsodium_boundary_and_full_page_detached_vectors() {
        use crate::admission::AdmissionPolicy;
        use crate::memory::BufferPool;
        use crate::security::CryptoId;
        use crate::security::pair;
        use sha2::Digest;
        use sha2::Sha256;
        let env = racer_io::Env::host();

        // SHA-256 of the complete ciphertext plus detached tag, independently
        // generated with libsodium 1.0.18. Reproduce with aead_vectors.py.
        // Hashes avoid checking in 32 MiB of near-full/full-page ciphertext.
        let vectors = [
            (
                1,
                "902d04fe2515d8e144bc18f48ec9828b4a44bbc94e4074cc512728a3d9bd83a2",
            ),
            (
                15,
                "d71434e67dbe2cbd2f254293d7af6b496340706f95dc5eacf54ccc22cb94ffed",
            ),
            (
                16,
                "6f67d58769c63fdab1053d90563a1b94df60b16f2e6dc7db97071d4d3b8ca1e3",
            ),
            (
                17,
                "817267b777ab2af3ed1f1a3dea907d8e3f9f6f359473a7399c7332f251770f8a",
            ),
            (
                63,
                "2ec02cd29dccaf7f31848a1c9356a5d4b316488cb8cd5669b092ede5bd88c06a",
            ),
            (
                64,
                "b37dc286b2c84a6fe79556aa79d8e53194536cd5f287706a0abf166f4056d2fa",
            ),
            (
                65,
                "dd719fe6bd5d0dd5805384d836e1e467e2887034d56c392d38df506c995e1380",
            ),
            (
                255,
                "538f9ef2d45a671c3eb94cdc7d2c0329601533c53c7cdc030f67bea786aec6b5",
            ),
            (
                256,
                "9db1041bf3cde1aafc0f78367712fe1a6e81970f934cabddd8a85938c3b90923",
            ),
            (
                257,
                "3939acb09041e32debc0183bffaa95a18a3594f7eeaaf0467a90da9f1fc9736b",
            ),
            (
                16777215,
                "002a3c9d0a158493c46cd3cdb66d8dfe06b5edbeb527f12d2536e1d5b616c4d6",
            ),
            (
                16777216,
                "bbf1eee5774267cf76c4aea9e8426da764b7799d713e848c3b9850120864728d",
            ),
        ];
        let keys = crate::test_support::security::keys(&env);
        let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
            crate::test_support::cluster::config(false).limits,
        )));
        let pool = BufferPool::new(admission.clone());
        let (io, _port) = pair(WorkerId(0), 1, std::num::NonZeroUsize::new(1).unwrap());
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        for (sequence, (length, expected)) in vectors.into_iter().enumerate() {
            let mut descriptor = envelope();
            descriptor.key_id = KeyId([1; 16]); // Fixed key ID from aead_vectors.py.
            descriptor.plaintext_length = length as u32;
            descriptor.ciphertext_length = length as u32 + 16;
            let cache = &descriptor.page.version.object.cache;
            let raw: Vec<u8> = (0..length)
                .map(|i| (i as u8).wrapping_mul(31).wrapping_add(7))
                .collect();
            let mut encrypted = vec![0; length + 16];
            racer_crypto::seal_credentials(
                &crate::test_support::test_vector([7; 32]),
                &descriptor.nonce.0,
                &page_aad(&descriptor).unwrap(),
                &raw,
                &mut encrypted,
            )
            .unwrap();
            assert_eq!(
                format!("{:x}", Sha256::digest(&encrypted)),
                expected,
                "length={length}"
            );
            // Exercise the engine with an installable key ID
            // after checking the independent known-answer digest above.
            descriptor.key_id = keys.active(cache, KeyPurpose::Page).unwrap().id();
            racer_crypto::seal(
                &crate::test_support::test_vector([7; 32]),
                &descriptor.nonce.0,
                &page_aad(&descriptor).unwrap(),
                &raw,
                &mut encrypted,
            )
            .unwrap();
            let current_digest = Sha256::digest(&encrypted);
            let original = pool
                .ciphertext(
                    admission
                        .reserve(Some(cache), ResourceClass::Ciphertext, length + 16)
                        .unwrap(),
                    descriptor.clone(),
                    encrypted,
                )
                .unwrap();
            let pointer = original.bytes().as_ptr();
            let Poll::Ready(Ok(permit)) = io.poll_reserve(
                &mut cx,
                CryptoId {
                    worker: WorkerId(0),
                    generation: 1,
                    sequence: sequence as u64 + 1,
                },
            ) else {
                panic!("reserve")
            };
            let completion = PageCryptoEngine::process(
                permit.job(
                    CryptoInput::Decrypt {
                        ciphertext: original,
                        plaintext: crate::memory::fixture_plaintext(
                            &admission,
                            Some(cache),
                            &vec![0; length],
                        ),
                    },
                    keys.active(cache, KeyPurpose::Page).unwrap(),
                    RequestScope::host(
                        RequestId([1; 16]),
                        std::time::Instant::now() + std::time::Duration::from_secs(10),
                    )
                    .unwrap(),
                ),
                &racer_io::WorkerCtx::host(),
            );
            let CryptoOutcome::Completed(CryptoOutput::Decrypted(clear, original)) =
                &completion.outcome
            else {
                panic!("decrypt length={length}")
            };
            assert_eq!(clear.bytes(), raw);
            assert_eq!(original.bytes().as_ptr(), pointer);
            assert_eq!(Sha256::digest(original.bytes()), current_digest);
            assert_eq!(
                admission.used(ResourceClass::Plaintext),
                length.max(1).next_multiple_of(4096)
            );
            assert_eq!(
                admission.used(ResourceClass::Ciphertext),
                (length + 16).next_multiple_of(page_alloc::buf::GRANULE)
            );
            drop(completion);
            assert_eq!(admission.used(ResourceClass::Plaintext), 0);
            assert_eq!(admission.used(ResourceClass::Ciphertext), 0);
        }
    }
    #[test]
    fn detached_authentication_failures_do_not_write_output_or_mutate_input() {
        let descriptor = envelope();
        let aad = page_aad(&descriptor).unwrap();
        let mut encrypted = [0; 5 + TAG_LEN];
        racer_crypto::seal(
            &crate::test_support::test_vector([7; 32]),
            &descriptor.nonce.0,
            &aad,
            b"hello",
            &mut encrypted,
        )
        .unwrap();
        for fault in 0..4 {
            let mut nonce = descriptor.nonce.0;
            let mut aad = aad.clone();
            let mut input = encrypted;
            match fault {
                0 => nonce[0] ^= 1,
                1 => aad[0] ^= 1,
                2 => input[0] ^= 1,
                _ => input[5] ^= 1,
            }
            let retained = input;
            // A nonzero sentinel proves a failed open wipes the output rather
            // than merely observing the zero-initialized production buffer.
            let mut output = [0xa5; 5];
            assert!(
                racer_crypto::open(
                    &crate::test_support::test_vector([7; 32]),
                    &nonce,
                    &aad,
                    &input,
                    &mut output
                )
                .is_err()
            );
            assert_eq!(output, [0; 5]);
            assert_eq!(input, retained);
        }
    }
    #[test]
    fn random_nonces_do_not_repeat() {
        let mut seen = std::collections::HashSet::new();
        let rng = racer_io::Rng::os();
        for _ in 0..1024 {
            assert!(seen.insert(fresh_nonce(&rng).unwrap().0));
        }
    }
    #[test]
    fn engine_preserves_failed_inputs_and_completion_capacity() {
        use crate::admission::AdmissionPolicy;
        use crate::memory::BufferPool;
        use crate::security::CryptoId;
        use crate::security::pair;
        let env = racer_io::Env::host();
        let keys = crate::test_support::security::keys(&env);
        let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
            crate::test_support::cluster::config(false).limits,
        )));
        let pool = BufferPool::new(admission.clone());
        let descriptor = envelope();
        let cache = &descriptor.page.version.object.cache;
        let (io, port) = pair(WorkerId(0), 1, std::num::NonZeroUsize::new(1).unwrap());
        let mut engine =
            PageCryptoEngine::new(CryptoRuntime::new(port, racer_io::WorkerCtx::host()));
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        for sequence in 1..=6 {
            let canceled = sequence == 2;
            let corrupt = sequence >= 3;
            let mut descriptor = descriptor.clone();
            let mut bytes = vec![0; 5 + TAG_LEN];
            racer_crypto::seal(
                &crate::test_support::test_vector([7; 32]),
                &descriptor.nonce.0,
                &page_aad(&descriptor).unwrap(),
                b"hello",
                &mut bytes,
            )
            .unwrap();
            match sequence {
                3 => bytes[0] ^= 1,
                4 => descriptor.nonce.0[0] ^= 1,
                5 => descriptor.page.number.0 += 1,
                6 => bytes[20] ^= 1,
                _ => {}
            }
            let cipher = pool
                .ciphertext(
                    admission
                        .reserve(Some(cache), ResourceClass::Ciphertext, 21)
                        .unwrap(),
                    descriptor.clone(),
                    bytes.clone(),
                )
                .unwrap();
            let original_pointer = cipher.bytes().as_ptr();
            let input = CryptoInput::Decrypt {
                ciphertext: cipher,
                plaintext: crate::memory::fixture_plaintext(&admission, Some(cache), &[0; 5]),
            };
            let scope = RequestScope::host(
                RequestId([1; 16]),
                std::time::Instant::now() + std::time::Duration::from_secs(10),
            )
            .unwrap();
            if canceled {
                scope.cancel().unwrap();
            }
            let id = CryptoId {
                worker: WorkerId(0),
                generation: 1,
                sequence,
            };
            let Poll::Ready(Ok(permit)) = io.poll_reserve(&mut cx, id) else {
                panic!("reserve");
            };
            assert!(
                io.try_submit(permit.job(
                    input,
                    keys.active(cache, KeyPurpose::Page).unwrap(),
                    scope
                ))
                .is_ok()
            );
            engine
                .poll_budgeted(&mut Context::from_waker(futures::task::noop_waker_ref()), 1)
                .unwrap();
            let next = CryptoId {
                sequence: sequence + 1,
                ..id
            };
            assert!(io.poll_reserve(&mut cx, next).is_pending());
            let Poll::Ready(Ok(Some(completion))) = io.poll_completion(&mut cx) else {
                panic!("completion");
            };
            assert_eq!(completion.id(), id);
            assert!(io.poll_reserve(&mut cx, next).is_pending());
            assert_eq!(completion._key.as_ref().unwrap().id(), descriptor.key_id);
            match &completion.outcome {
                CryptoOutcome::Completed(CryptoOutput::Decrypted(clear, original)) => {
                    assert!(!canceled && !corrupt);
                    assert_eq!(clear.bytes(), b"hello");
                    assert_eq!(original.bytes().as_ptr(), original_pointer);
                }
                CryptoOutcome::Failed {
                    input:
                        CryptoInput::Decrypt {
                            ciphertext,
                            plaintext,
                        },
                    error,
                } => {
                    assert_eq!(
                        *error,
                        if canceled {
                            Error::Canceled
                        } else {
                            Error::CorruptRecord
                        }
                    );
                    assert_eq!(ciphertext.bytes(), bytes);
                    assert_eq!(ciphertext.bytes().as_ptr(), original_pointer);
                    assert_eq!(plaintext.charge().amount(), page_alloc::buf::GRANULE);
                }
                _ => panic!("wrong outcome"),
            }
            assert_eq!(
                admission.used(ResourceClass::Plaintext),
                page_alloc::buf::GRANULE
            );
            assert_eq!(
                admission.used(ResourceClass::Ciphertext),
                page_alloc::buf::GRANULE
            );
            drop(completion);
            assert_eq!(admission.used(ResourceClass::Plaintext), 0);
            assert_eq!(admission.used(ResourceClass::Ciphertext), 0);
        }
    }
    /// Two I/O workers sharing one crypto thread each get disk-aligned,
    /// zero-padded ciphertext from, and returned to, their own pool.
    #[test]
    fn encryption_seals_into_requesting_worker_aligned_pool() {
        use crate::admission::AdmissionPolicy;
        use crate::memory::BufferPool;
        let env = racer_io::Env::host();
        let keys = Rc::new(crate::test_support::security::keys(&env));
        let page = envelope().page;
        let cache = page.version.object.cache.clone();
        let alignment = crate::memory::default_disk_alignment();
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        let mut holders = Vec::new();
        let mut engines = Vec::new();
        for worker in 0..2 {
            let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
                crate::test_support::cluster::config(false).limits,
            )));
            let pool = BufferPool::new(admission.clone());
            let (io, port) = pair(WorkerId(worker), 1, NonZeroUsize::new(1).unwrap());
            let crypto =
                PageCrypto::new(keys.clone(), Rc::new(CryptoClient::new(io)), pool.clone());
            holders.push((admission, pool, crypto));
            // One crypto thread (this one) drives both workers' queues.
            engines.push(PageCryptoEngine::new(CryptoRuntime::new(
                port,
                racer_io::WorkerCtx::host(),
            )));
        }
        let scope = RequestScope::host(
            RequestId([1; 16]),
            std::time::Instant::now() + std::time::Duration::from_secs(10),
        )
        .unwrap();
        let mut futures = Vec::new();
        for (index, (admission, pool, crypto)) in holders.iter().enumerate() {
            let length = 5000 + index;
            let mut plaintext = pool
                .plaintext(
                    admission
                        .reserve(Some(&cache), ResourceClass::Plaintext, length)
                        .unwrap(),
                    length,
                )
                .unwrap();
            {
                use racer_io::ring::IoBuffer;
                plaintext.bytes_mut().unwrap().fill(index as u8 + 1);
            }
            // Fill reserves the exact ciphertext length; the pool upgrades it.
            let reservation = admission
                .reserve(Some(&cache), ResourceClass::Ciphertext, length + 16)
                .unwrap();
            let mut future = crypto.encrypt(
                page.clone(),
                racer_wire::object::PageSize::DEFAULT,
                plaintext,
                reservation,
                &scope,
            );
            assert!(future.as_mut().poll(&mut cx).is_pending());
            futures.push(future);
        }
        let mut done: Vec<_> = futures.iter().map(|_| None).collect();
        for _ in 0..16 {
            for engine in &mut engines {
                engine.poll_budgeted(&mut cx, 4).unwrap();
            }
            for (_, _, crypto) in &holders {
                crypto.client.poll_budgeted(4).unwrap();
            }
            for (slot, future) in done.iter_mut().zip(&mut futures) {
                if slot.is_none()
                    && let Poll::Ready(result) = future.as_mut().poll(&mut cx)
                {
                    *slot = Some(result.unwrap());
                }
            }
        }
        drop(futures);
        let results: Vec<_> = done
            .into_iter()
            .enumerate()
            .map(|(index, slot)| {
                let (clear, cipher) = slot.expect("encryption completes");
                (index, clear, cipher)
            })
            .collect();
        for (index, clear, cipher) in &results {
            let length = 5000 + index;
            assert_eq!(clear.bytes().len(), length);
            assert_eq!(cipher.bytes().len(), length + 16);
            let body = cipher
                .disk_body(alignment)
                .expect("disk-aligned ciphertext");
            assert!(cipher.is_disk_aligned(alignment));
            assert_eq!(body.as_ptr(), cipher.bytes().as_ptr());
            assert_eq!(body.len(), (length + 16).next_multiple_of(4096));
            assert!(body[length + 16..].iter().all(|byte| *byte == 0));
            let mut decrypted = vec![0; length];
            racer_crypto::open(
                &crate::test_support::test_vector([7; 32]),
                &cipher.envelope().nonce.0,
                &page_aad(cipher.envelope()).unwrap(),
                cipher.bytes(),
                &mut decrypted,
            )
            .unwrap();
            assert!(decrypted.iter().all(|byte| *byte == *index as u8 + 1));
        }
        for (_, pool, _) in &holders {
            assert_eq!(pool.disk_idle_bytes(), 0);
        }
        drop(results);
        for (admission, pool, _) in &holders {
            // Each page returned to the pool of the worker that requested it,
            // and idle storage keeps no Ciphertext admission.
            assert!(pool.disk_idle_bytes() > 0);
            assert_eq!(admission.used(ResourceClass::Ciphertext), 0);
        }
    }
    /// Helpers sharing a NUMA group take a sibling lane's backlog, return the
    /// completions to the source lane, and wake an idle sibling.
    #[test]
    fn shared_helpers_take_backlog_and_complete_on_source_lane() {
        use crate::admission::AdmissionPolicy;
        use crate::memory::BufferPool;
        struct Count(std::sync::atomic::AtomicUsize);
        impl futures::task::ArcWake for Count {
            fn wake_by_ref(this: &Arc<Self>) {
                this.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let env = racer_io::Env::host();
        let keys = Rc::new(crate::test_support::security::keys(&env));
        let page = envelope().page;
        let cache = page.version.object.cache.clone();
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        let share = CryptoShare::new(2);
        let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
            crate::test_support::cluster::config(false).limits,
        )));
        let pool = BufferPool::new(admission.clone());
        let mut engines = Vec::new();
        let mut clients = Vec::new();
        for worker in 0..2 {
            let (io, port) = pair(WorkerId(worker), 1, NonZeroUsize::new(4).unwrap());
            share.install(usize::from(worker), port);
            clients.push(Rc::new(CryptoClient::new(io)));
            engines.push(PageCryptoEngine::new(CryptoRuntime::shared(
                share.clone(),
                usize::from(worker),
                racer_io::WorkerCtx::host(),
            )));
        }
        let metrics = crate::telemetry::Metrics::default();
        clients[0].set_metrics(metrics.clone());
        // The thief finds no work and advertises itself idle.
        let idle = Arc::new(Count(std::sync::atomic::AtomicUsize::new(0)));
        let idle_waker = futures::task::waker(idle.clone());
        engines[1]
            .poll_budgeted(&mut Context::from_waker(&idle_waker), 1)
            .unwrap();
        assert_eq!(idle.0.load(Ordering::SeqCst), 0);
        let crypto = PageCrypto::new(keys, clients[0].clone(), pool.clone());
        let scope = RequestScope::host(
            RequestId([1; 16]),
            std::time::Instant::now() + std::time::Duration::from_secs(10),
        )
        .unwrap();
        let mut futures = Vec::new();
        for index in 0..3 {
            let length = 4000 + index;
            let plaintext = pool
                .plaintext(
                    admission
                        .reserve(Some(&cache), ResourceClass::Plaintext, length)
                        .unwrap(),
                    length,
                )
                .unwrap();
            let reservation = admission
                .reserve(Some(&cache), ResourceClass::Ciphertext, length + 16)
                .unwrap();
            let mut future = crypto.encrypt(
                page.clone(),
                racer_wire::object::PageSize::DEFAULT,
                plaintext,
                reservation,
                &scope,
            );
            assert!(future.as_mut().poll(&mut cx).is_pending());
            futures.push(future);
        }
        // The idle helper was woken once by the submissions; the busy helper
        // takes one job and leaves the rest visible to its sibling.
        assert_eq!(idle.0.load(Ordering::SeqCst), 1);
        engines[0].poll_budgeted(&mut cx, 1).unwrap();
        engines[1].poll_budgeted(&mut cx, 4).unwrap();
        engines[0].poll_budgeted(&mut cx, 4).unwrap();
        clients[0].poll_budgeted(8).unwrap();
        for future in &mut futures {
            assert!(matches!(future.as_mut().poll(&mut cx), Poll::Ready(Ok(_))));
        }
        // Every job came from the same lane, so no helper switched lanes.
        assert_eq!(metrics.count(crate::telemetry::Event::CryptoStolenJobs), 0);
        drop(futures);
        // Drained is share-wide: both lanes must close before any helper is done.
        clients[0].port.close_submissions().unwrap();
        engines[0].poll_budgeted(&mut cx, 1).unwrap();
        assert!(!engines[0].is_drained());
        clients[1].port.close_submissions().unwrap();
        engines[0].poll_budgeted(&mut cx, 1).unwrap();
        assert!(engines[0].is_drained());
        assert!(engines[1].is_drained());
    }
    /// A helper whose local lane never runs empty still alternates to the
    /// foreign queue, so a job forwarded from another node completes.
    #[test]
    fn forwarded_job_runs_while_local_lane_stays_backlogged() {
        use crate::admission::AdmissionPolicy;
        use crate::memory::BufferPool;
        use crate::security::CryptoId;
        use crate::security::pair;
        const DRIVE_CALLS: u64 = 4;
        let env = racer_io::Env::host();
        let keys = crate::test_support::security::keys(&env);
        let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
            crate::test_support::cluster::config(false).limits,
        )));
        let pool = BufferPool::new(admission.clone());
        let descriptor = envelope();
        let cache = &descriptor.page.version.object.cache;
        let scope = RequestScope::host(
            RequestId([5; 16]),
            std::time::Instant::now() + std::time::Duration::from_secs(10),
        )
        .unwrap();
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        // The far node's helper has a local lane that never runs dry: twice as
        // many jobs are queued as budget-one turns that will be driven.
        let far = CryptoShare::on_node(1, Some(1));
        let (far_io, far_port) = pair(WorkerId(1), 1, NonZeroUsize::new(16).unwrap());
        far.install(0, far_port);
        let mut engine = PageCryptoEngine::new(CryptoRuntime::shared(
            far.clone(),
            0,
            racer_io::WorkerCtx::host(),
        ));
        for sequence in 0..DRIVE_CALLS * 2 {
            let plaintext = pool
                .plaintext(
                    admission
                        .reserve(Some(cache), ResourceClass::Plaintext, 5)
                        .unwrap(),
                    5,
                )
                .unwrap();
            let reservation = admission
                .reserve(Some(cache), ResourceClass::Ciphertext, 5 + TAG_LEN)
                .unwrap();
            let Poll::Ready(Ok(permit)) = far_io.poll_reserve(
                &mut cx,
                CryptoId {
                    worker: WorkerId(1),
                    generation: 1,
                    sequence,
                },
            ) else {
                panic!("reserve local job");
            };
            assert!(
                far_io
                    .try_submit(permit.job(
                        CryptoInput::Encrypt {
                            page_size: racer_wire::object::PageSize::DEFAULT,
                            page: descriptor.page.clone(),
                            plaintext,
                            ciphertext: crate::memory::fixture_encrypt_output(
                                &admission,
                                reservation
                            ),
                        },
                        keys.active(cache, KeyPurpose::Page).unwrap(),
                        scope.clone(),
                    ))
                    .is_ok()
            );
        }
        // The near node's helper forwards one decrypt into the far node's
        // foreign queue.
        let near = CryptoShare::on_node(1, Some(0));
        CryptoShare::link(&[near.clone(), far.clone()]);
        let (near_io, near_port) = pair(WorkerId(9), 1, NonZeroUsize::new(1).unwrap());
        near.install(0, near_port);
        let mut near_engine = PageCryptoEngine::new(CryptoRuntime::shared(
            near.clone(),
            0,
            racer_io::WorkerCtx::host(),
        ));
        let mut ciphertext = vec![0; 5 + TAG_LEN];
        racer_crypto::seal(
            &crate::test_support::test_vector([7; 32]),
            &descriptor.nonce.0,
            &page_aad(&descriptor).unwrap(),
            b"hello",
            &mut ciphertext,
        )
        .unwrap();
        let cipher = pool
            .ciphertext(
                admission
                    .reserve(Some(cache), ResourceClass::Ciphertext, ciphertext.len())
                    .unwrap(),
                descriptor.clone(),
                ciphertext,
            )
            .unwrap();
        let id = CryptoId {
            worker: WorkerId(9),
            generation: 1,
            sequence: 0,
        };
        let Poll::Ready(Ok(permit)) = near_io.poll_reserve(&mut cx, id) else {
            panic!("reserve forwarded job");
        };
        let mut job = permit.job(
            CryptoInput::Decrypt {
                ciphertext: cipher,
                plaintext: crate::memory::fixture_plaintext(&admission, Some(cache), &[0; 5]),
            },
            keys.active(cache, KeyPurpose::Page).unwrap(),
            scope,
        );
        job.permit.measurement.node = Some(1);
        assert!(near_io.try_submit(job).is_ok());
        near_engine.poll_budgeted(&mut cx, 1).unwrap();
        assert_eq!(far.foreign().jobs.len(), 1);
        // Every turn starts with local work still queued, so the foreign job
        // only runs if the helper alternates its preferred source.
        for _ in 0..DRIVE_CALLS {
            engine.poll_budgeted(&mut cx, 1).unwrap();
            assert!(
                far.slot(0).as_ref().unwrap().port.has_jobs(),
                "local lane must stay backlogged"
            );
        }
        let Poll::Ready(Ok(Some(completion))) = near_io.poll_completion(&mut cx) else {
            panic!("the forwarded job completed on its origin lane");
        };
        assert_eq!(completion.id(), id);
        assert!(completion.permit.measurement.forwarded);
        assert!(matches!(
            completion.outcome,
            CryptoOutcome::Completed(CryptoOutput::Decrypted(..))
        ));
    }
    /// A valid decrypt job reserved on `io` and labeled for NUMA node `node`.
    fn forwarding_job(
        admission: &Rc<flow_control::Quotas<AdmissionPolicy>>,
        keys: &Keyring,
        io: &IoCryptoPort,
        descriptor: &PageEnvelope,
        sequence: u64,
        node: Option<u16>,
    ) -> CryptoJob {
        let cache = &descriptor.page.version.object.cache;
        let mut bytes = vec![0; 5 + TAG_LEN];
        racer_crypto::seal(
            &crate::test_support::test_vector([7; 32]),
            &descriptor.nonce.0,
            &page_aad(descriptor).unwrap(),
            b"hello",
            &mut bytes,
        )
        .unwrap();
        let ciphertext = CiphertextPage {
            pinned: true,
            provenance: None,
            inner: Arc::new(crate::memory::CiphertextBytes {
                pins: Default::default(),
                envelope: descriptor.clone(),
                storage: crate::memory::fixture_ciphertext_storage(admission, Some(cache), &bytes),
            }),
        };
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        let id = CryptoId {
            worker: WorkerId(0),
            generation: 1,
            sequence,
        };
        let Poll::Ready(Ok(permit)) = io.poll_reserve(&mut cx, id) else {
            panic!("reserve forwarding job");
        };
        let mut job = permit.job(
            CryptoInput::Decrypt {
                ciphertext,
                plaintext: crate::memory::fixture_plaintext(admission, Some(cache), &[0; 5]),
            },
            keys.active(cache, KeyPurpose::Page).unwrap(),
            RequestScope::host(
                RequestId([sequence as u8 + 1; 16]),
                std::time::Instant::now() + std::time::Duration::from_secs(10),
            )
            .unwrap(),
        );
        job.permit.measurement.node = node;
        job
    }
    /// A linked peer with no attached helper must not retain a forwarded job:
    /// the origin runs it locally, as when the peer's helpers have exited.
    #[test]
    fn forward_without_a_peer_helper_returns_the_job_locally() {
        let env = racer_io::Env::host();
        let keys = crate::test_support::security::keys(&env);
        let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
            crate::test_support::cluster::config(false).limits,
        )));
        let descriptor = envelope();
        let near = CryptoShare::on_node(1, Some(0));
        let far = CryptoShare::on_node(1, Some(1));
        CryptoShare::link(&[near.clone(), far.clone()]);
        let (io, _port) = pair(WorkerId(0), 1, NonZeroUsize::new(2).unwrap());
        let job = forwarding_job(&admission, &keys, &io, &descriptor, 0, Some(1));
        let Some(job) = near.forward(0, job) else {
            panic!("a peer without an attached helper must return the job");
        };
        assert!(!job.permit.measurement.forwarded);
        assert!(far.foreign().jobs.is_empty());
    }
    /// Attaching a helper to the peer preserves forwarding: the job waits in
    /// the peer's foreign queue for that helper to run it.
    #[test]
    fn forward_to_an_attached_peer_helper_queues_the_job() {
        let env = racer_io::Env::host();
        let keys = crate::test_support::security::keys(&env);
        let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
            crate::test_support::cluster::config(false).limits,
        )));
        let descriptor = envelope();
        let near = CryptoShare::on_node(1, Some(0));
        let far = CryptoShare::on_node(1, Some(1));
        CryptoShare::link(&[near.clone(), far.clone()]);
        let far_engine = PageCryptoEngine::new(CryptoRuntime::shared(
            far.clone(),
            0,
            racer_io::WorkerCtx::host(),
        ));
        let (io, _port) = pair(WorkerId(0), 1, NonZeroUsize::new(2).unwrap());
        let job = forwarding_job(&admission, &keys, &io, &descriptor, 0, Some(1));
        assert!(near.forward(0, job).is_none());
        assert_eq!(far.foreign().jobs.len(), 1);
        drop(far.take_foreign().expect("queued forwarded job"));
        drop(far_engine);
    }
    /// After the peer's last helper detaches and closes its foreign queue,
    /// forwarding returns the job to the origin instead of queueing it where
    /// no helper can run it.
    #[test]
    fn forward_after_the_peers_last_helper_detaches_returns_the_job_locally() {
        let env = racer_io::Env::host();
        let keys = crate::test_support::security::keys(&env);
        let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
            crate::test_support::cluster::config(false).limits,
        )));
        let descriptor = envelope();
        let near = CryptoShare::on_node(1, Some(0));
        let far = CryptoShare::on_node(1, Some(1));
        CryptoShare::link(&[near.clone(), far.clone()]);
        let far_engine = PageCryptoEngine::new(CryptoRuntime::shared(
            far.clone(),
            0,
            racer_io::WorkerCtx::host(),
        ));
        drop(far_engine);
        assert!(far.foreign().closed);
        let (io, _port) = pair(WorkerId(0), 1, NonZeroUsize::new(2).unwrap());
        let job = forwarding_job(&admission, &keys, &io, &descriptor, 0, Some(1));
        let Some(job) = near.forward(0, job) else {
            panic!("a peer whose last helper detached must return the job");
        };
        assert!(!job.permit.measurement.forwarded);
        assert!(far.foreign().jobs.is_empty());
    }
    /// Separate shares never expose one lane's backlog to another helper.
    #[test]
    fn separate_shares_do_not_take_each_others_jobs() {
        let (io, port) = pair(WorkerId(0), 1, NonZeroUsize::new(1).unwrap());
        let (_io, other) = pair(WorkerId(1), 1, NonZeroUsize::new(1).unwrap());
        let engine = PageCryptoEngine::new(CryptoRuntime::new(port, racer_io::WorkerCtx::host()));
        let thief = PageCryptoEngine::new(CryptoRuntime::new(other, racer_io::WorkerCtx::host()));
        assert!(!Arc::ptr_eq(&engine.share, &thief.share));
        drop(io);
    }
    /// One lane and three helpers: every helper takes and completes a job from
    /// the single lane, then all see the share drained after closure.
    #[test]
    fn one_lane_three_helpers_all_take_and_complete_jobs() {
        use crate::admission::AdmissionPolicy;
        use crate::memory::BufferPool;
        let env = racer_io::Env::host();
        let keys = Rc::new(crate::test_support::security::keys(&env));
        let page = envelope().page;
        let cache = page.version.object.cache.clone();
        let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
            crate::test_support::cluster::config(false).limits,
        )));
        let pool = BufferPool::new(admission.clone());
        let share = CryptoShare::new(1);
        let (io, port) = pair(WorkerId(0), 1, NonZeroUsize::new(8).unwrap());
        share.install(0, port);
        let client = Rc::new(CryptoClient::new(io));
        let crypto = PageCrypto::new(keys, client.clone(), pool.clone());
        let mut engines = (0..3)
            .map(|helper| {
                PageCryptoEngine::new(CryptoRuntime::shared(
                    share.clone(),
                    helper,
                    racer_io::WorkerCtx::host(),
                ))
            })
            .collect::<Vec<_>>();
        let scope = RequestScope::host(
            RequestId([4; 16]),
            std::time::Instant::now() + std::time::Duration::from_secs(10),
        )
        .unwrap();
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        let mut futures = Vec::new();
        for index in 0..3 {
            let length = 3000 + index;
            let plaintext = pool
                .plaintext(
                    admission
                        .reserve(Some(&cache), ResourceClass::Plaintext, length)
                        .unwrap(),
                    length,
                )
                .unwrap();
            let reservation = admission
                .reserve(Some(&cache), ResourceClass::Ciphertext, length + 16)
                .unwrap();
            let mut future = crypto.encrypt(
                page.clone(),
                racer_wire::object::PageSize::DEFAULT,
                plaintext,
                reservation,
                &scope,
            );
            assert!(future.as_mut().poll(&mut cx).is_pending());
            futures.push(future);
        }
        // Each helper takes exactly one queued job from the one lane.
        for engine in &mut engines {
            engine.poll_budgeted(&mut cx, 1).unwrap();
        }
        client.poll_budgeted(8).unwrap();
        for future in &mut futures {
            assert!(matches!(future.as_mut().poll(&mut cx), Poll::Ready(Ok(_))));
        }
        drop(futures);
        client.port.close_submissions().unwrap();
        for engine in &mut engines {
            engine.poll_budgeted(&mut cx, 1).unwrap();
            assert!(engine.is_drained());
        }
    }
    /// A taken page wakes an idle sibling before its own crypto runs, so the
    /// second page of a batch does not wait behind a full-page AEAD. The
    /// probe observes the source lane still in flight at the wake, which is
    /// before `finish` publishes the first completion.
    #[test]
    fn taken_page_wakes_sibling_before_processing() {
        use crate::admission::AdmissionPolicy;
        use crate::memory::BufferPool;
        use std::sync::atomic::AtomicUsize;
        struct Probe {
            share: Arc<CryptoShare>,
            wakes: AtomicUsize,
            in_flight_on_wake: AtomicUsize,
        }
        impl futures::task::ArcWake for Probe {
            fn wake_by_ref(this: &Arc<Self>) {
                this.wakes.fetch_add(1, Ordering::SeqCst);
                let slot = this.share.slot(0);
                let shared = slot.as_ref().unwrap();
                this.in_flight_on_wake
                    .store(shared.in_flight, Ordering::SeqCst);
            }
        }
        let env = racer_io::Env::host();
        let keys = Rc::new(crate::test_support::security::keys(&env));
        let page = envelope().page;
        let cache = page.version.object.cache.clone();
        let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
            crate::test_support::cluster::config(false).limits,
        )));
        let pool = BufferPool::new(admission.clone());
        let share = CryptoShare::new(1);
        let (io, port) = pair(WorkerId(0), 1, NonZeroUsize::new(4).unwrap());
        share.install(0, port);
        // Isolate the sibling wake from submission wakes; only the backlog
        // check under test may wake the probe.
        share
            .slot(0)
            .as_ref()
            .unwrap()
            .port
            .register_notification(futures::task::noop_waker_ref());
        let client = Rc::new(CryptoClient::new(io));
        let crypto = PageCrypto::new(keys, client.clone(), pool.clone());
        let mut busy = PageCryptoEngine::new(CryptoRuntime::shared(
            share.clone(),
            0,
            racer_io::WorkerCtx::host(),
        ));
        let mut idle = PageCryptoEngine::new(CryptoRuntime::shared(
            share.clone(),
            1,
            racer_io::WorkerCtx::host(),
        ));
        let probe = Arc::new(Probe {
            share: share.clone(),
            wakes: AtomicUsize::new(0),
            in_flight_on_wake: AtomicUsize::new(usize::MAX),
        });
        let probe_waker = futures::task::waker(probe.clone());
        idle.register_driver(&probe_waker);
        // The idle helper parks with a noop poll waker, so only its driver
        // can report a sibling wake.
        idle.poll_budgeted(&mut Context::from_waker(futures::task::noop_waker_ref()), 1)
            .unwrap();
        let scope = RequestScope::host(
            RequestId([13; 16]),
            std::time::Instant::now() + std::time::Duration::from_secs(10),
        )
        .unwrap();
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        let mut futures = Vec::new();
        for index in 0..2 {
            let length = 3000 + index;
            let plaintext = pool
                .plaintext(
                    admission
                        .reserve(Some(&cache), ResourceClass::Plaintext, length)
                        .unwrap(),
                    length,
                )
                .unwrap();
            let reservation = admission
                .reserve(Some(&cache), ResourceClass::Ciphertext, length + 16)
                .unwrap();
            let mut future = crypto.encrypt(
                page.clone(),
                racer_wire::object::PageSize::DEFAULT,
                plaintext,
                reservation,
                &scope,
            );
            assert!(future.as_mut().poll(&mut cx).is_pending());
            futures.push(future);
        }
        assert_eq!(
            probe.wakes.load(Ordering::SeqCst),
            0,
            "submissions must not wake the isolated sibling"
        );
        // One budget-one turn takes and processes exactly the first page, and
        // must wake the sibling before that page's completion exists.
        busy.poll_budgeted(&mut cx, 1).unwrap();
        assert_eq!(probe.wakes.load(Ordering::SeqCst), 1);
        assert_eq!(
            probe.in_flight_on_wake.load(Ordering::SeqCst),
            1,
            "sibling wake must precede the first page's completion"
        );
        // The woken sibling takes the second page; both pages complete.
        idle.poll_budgeted(&mut cx, 1).unwrap();
        client.poll_budgeted(4).unwrap();
        for future in &mut futures {
            assert!(matches!(future.as_mut().poll(&mut cx), Poll::Ready(Ok(_))));
        }
        assert_eq!(probe.wakes.load(Ordering::SeqCst), 1);
    }
    /// Drained is share-wide: a helper stays pending while another helper
    /// still runs a stolen job from the only lane.
    #[test]
    fn shared_drain_waits_for_stolen_in_flight_job() {
        use crate::admission::AdmissionPolicy;
        use crate::memory::BufferPool;
        let env = racer_io::Env::host();
        let keys = Rc::new(crate::test_support::security::keys(&env));
        let page = envelope().page;
        let cache = page.version.object.cache.clone();
        let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
            crate::test_support::cluster::config(false).limits,
        )));
        let pool = BufferPool::new(admission.clone());
        let share = CryptoShare::new(1);
        let (io, port) = pair(WorkerId(0), 1, NonZeroUsize::new(4).unwrap());
        share.install(0, port);
        let client = Rc::new(CryptoClient::new(io));
        let crypto = PageCrypto::new(keys, client.clone(), pool.clone());
        let mut engines = (0..2)
            .map(|helper| {
                PageCryptoEngine::new(CryptoRuntime::shared(
                    share.clone(),
                    helper,
                    racer_io::WorkerCtx::host(),
                ))
            })
            .collect::<Vec<_>>();
        let scope = RequestScope::host(
            RequestId([5; 16]),
            std::time::Instant::now() + std::time::Duration::from_secs(10),
        )
        .unwrap();
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        let plaintext = pool
            .plaintext(
                admission
                    .reserve(Some(&cache), ResourceClass::Plaintext, 3000)
                    .unwrap(),
                3000,
            )
            .unwrap();
        let reservation = admission
            .reserve(Some(&cache), ResourceClass::Ciphertext, 3016)
            .unwrap();
        let mut future = crypto.encrypt(
            page,
            racer_wire::object::PageSize::DEFAULT,
            plaintext,
            reservation,
            &scope,
        );
        assert!(future.as_mut().poll(&mut cx).is_pending());
        // Take the job without publishing, as if another helper is still running it.
        let mut cursor = 0;
        let (source, job) = share.take(&mut cursor).unwrap().unwrap();
        client.port.close_submissions().unwrap();
        engines[1].poll_budgeted(&mut cx, 1).unwrap();
        assert!(!engines[1].is_drained(), "a stolen job is still in flight");
        let completion = PageCryptoEngine::process(job, engines[0].ctx());
        share.finish(source, completion);
        engines[1].poll_budgeted(&mut cx, 1).unwrap();
        assert!(engines[1].is_drained());
        client.poll_budgeted(2).unwrap();
        assert!(matches!(future.as_mut().poll(&mut cx), Poll::Ready(Ok(_))));
    }
    /// A helper that records the lane closure must wake every drain parked on
    /// the share, not just the most recently idle one. Otherwise the helpers
    /// left parked can stall after the others observe the share drained.
    #[test]
    fn lane_closure_wakes_every_parked_helper_drain() {
        use std::sync::atomic::AtomicUsize;
        let share = CryptoShare::new(1);
        let (io, port) = pair(WorkerId(0), 1, NonZeroUsize::new(4).unwrap());
        share.install(0, port);
        // Isolate the closure wake from the lane port's dispatcher wake, which
        // would otherwise wake one parked helper before the closure is seen.
        share
            .slot(0)
            .as_ref()
            .unwrap()
            .port
            .register_notification(futures::task::noop_waker_ref());
        let scope = RequestScope::host(
            RequestId([9; 16]),
            std::time::Instant::now() + std::time::Duration::from_secs(10),
        )
        .unwrap();
        let mut engines = (0..3)
            .map(|helper| {
                PageCryptoEngine::new(CryptoRuntime::shared(
                    share.clone(),
                    helper,
                    racer_io::WorkerCtx::host(),
                ))
            })
            .collect::<Vec<_>>();
        let counts = (0..3)
            .map(|_| Arc::new(WakeCount(AtomicUsize::new(0))))
            .collect::<Vec<_>>();
        let wakers = counts
            .iter()
            .map(|count| futures::task::waker(count.clone()))
            .collect::<Vec<_>>();
        let mut drains = engines
            .iter_mut()
            .map(|engine| engine.drain(&scope))
            .collect::<Vec<_>>();
        // Two helpers find no work and park with distinct counting wakers.
        for index in 0..2 {
            let mut cx = Context::from_waker(&wakers[index]);
            assert!(drains[index].as_mut().poll(&mut cx).is_pending());
        }
        // The third helper observes the closure; both parked drains must wake.
        io.close_submissions().unwrap();
        let mut cx = Context::from_waker(&wakers[2]);
        assert!(matches!(
            drains[2].as_mut().poll(&mut cx),
            Poll::Ready(Ok(()))
        ));
        assert_eq!(counts[0].0.load(Ordering::SeqCst), 1);
        assert_eq!(counts[1].0.load(Ordering::SeqCst), 1);
        // Every drain rechecks and completes.
        for index in 0..3 {
            let mut cx = Context::from_waker(&wakers[index]);
            assert!(matches!(
                drains[index].as_mut().poll(&mut cx),
                Poll::Ready(Ok(()))
            ));
        }
    }
    /// A noop poll waker must not hide a parked helper from its registered
    /// driver when a drain transition wakes every parked helper.
    #[test]
    fn lane_closure_wakes_driver_of_noop_parked_helper() {
        use std::sync::atomic::AtomicUsize;
        let share = CryptoShare::new(1);
        let (io, port) = pair(WorkerId(0), 1, NonZeroUsize::new(4).unwrap());
        share.install(0, port);
        // Isolate the closure wake from the lane port's dispatcher wake, which
        // would otherwise wake one parked helper before the closure is seen.
        share
            .slot(0)
            .as_ref()
            .unwrap()
            .port
            .register_notification(futures::task::noop_waker_ref());
        let scope = RequestScope::host(
            RequestId([10; 16]),
            std::time::Instant::now() + std::time::Duration::from_secs(10),
        )
        .unwrap();
        let mut engines = (0..3)
            .map(|helper| {
                PageCryptoEngine::new(CryptoRuntime::shared(
                    share.clone(),
                    helper,
                    racer_io::WorkerCtx::host(),
                ))
            })
            .collect::<Vec<_>>();
        let drivers = (0..3)
            .map(|_| Arc::new(WakeCount(AtomicUsize::new(0))))
            .collect::<Vec<_>>();
        let driver_wakers = drivers
            .iter()
            .map(|count| futures::task::waker(count.clone()))
            .collect::<Vec<_>>();
        for (engine, waker) in engines.iter().zip(&driver_wakers) {
            engine.register_driver(waker);
        }
        let mut drains = engines
            .iter_mut()
            .map(|engine| engine.drain(&scope))
            .collect::<Vec<_>>();
        // Two helpers park with noop poll wakers, so only their registered
        // drivers can wake them.
        for drain in drains.iter_mut().take(2) {
            assert!(
                drain
                    .as_mut()
                    .poll(&mut Context::from_waker(futures::task::noop_waker_ref()))
                    .is_pending()
            );
        }
        assert_eq!(drivers[0].0.load(Ordering::SeqCst), 0);
        assert_eq!(drivers[1].0.load(Ordering::SeqCst), 0);
        // The third helper observes the closure; both parked helpers' drivers
        // must wake so their drains recheck.
        io.close_submissions().unwrap();
        let mut cx = Context::from_waker(&driver_wakers[2]);
        assert!(matches!(
            drains[2].as_mut().poll(&mut cx),
            Poll::Ready(Ok(()))
        ));
        assert_eq!(drivers[0].0.load(Ordering::SeqCst), 1);
        assert_eq!(drivers[1].0.load(Ordering::SeqCst), 1);
        // Every drain rechecks and completes.
        for (index, drain) in drains.iter_mut().enumerate() {
            let mut cx = Context::from_waker(&driver_wakers[index]);
            assert!(matches!(drain.as_mut().poll(&mut cx), Poll::Ready(Ok(()))));
        }
    }
    /// A contended lane slot is possible backlog, not an empty lane: the
    /// holder may be publishing a completion while a job waits in the queue.
    #[test]
    fn contended_lane_slot_reports_backlog() {
        let share = CryptoShare::new(1);
        let (_io, port) = pair(WorkerId(0), 1, NonZeroUsize::new(4).unwrap());
        share.install(0, port);
        assert!(!share.has_backlog());
        let slot = share.slot(0);
        assert!(share.has_backlog());
        drop(slot);
        assert!(!share.has_backlog());
    }
    /// A lane whose client stopped submitting and whose queue is empty is
    /// backlog until a take records the closure, even when no job or deferred
    /// completion remains. A helper that skipped the lane while another helper
    /// held it must retry rather than park on the unrecorded closure.
    #[test]
    fn unrecorded_lane_closure_reports_backlog_until_take_records_it() {
        let share = CryptoShare::new(1);
        let (io, port) = pair(WorkerId(0), 1, NonZeroUsize::new(4).unwrap());
        share.install(0, port);
        assert!(!share.has_backlog());
        io.close_submissions().unwrap();
        assert!(!share.slot(0).as_ref().unwrap().closed);
        assert!(
            share.has_backlog(),
            "an unrecorded closure is backlog, not an empty lane"
        );
        let mut cursor = 0;
        assert!(share.take(&mut cursor).unwrap().is_none());
        assert!(share.slot(0).as_ref().unwrap().closed);
        assert!(
            !share.has_backlog(),
            "a recorded closure is no longer backlog"
        );
        assert!(share.is_drained());
    }
    /// The finding's race: helper B takes the lane's last job, the I/O side
    /// closes submissions, and B finishes the job before helper A's idle
    /// recheck after A skipped the lane. The empty lane still has an
    /// unrecorded closure, which is backlog: A's next turn records it and the
    /// share drains instead of A parking forever.
    #[test]
    fn stolen_last_job_unrecorded_closure_does_not_park_helper_drain() {
        use crate::admission::AdmissionPolicy;
        use crate::memory::BufferPool;
        let env = racer_io::Env::host();
        let keys = Rc::new(crate::test_support::security::keys(&env));
        let page = envelope().page;
        let cache = page.version.object.cache.clone();
        let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
            crate::test_support::cluster::config(false).limits,
        )));
        let pool = BufferPool::new(admission.clone());
        let share = CryptoShare::new(1);
        let (io, port) = pair(WorkerId(0), 1, NonZeroUsize::new(4).unwrap());
        share.install(0, port);
        let client = Rc::new(CryptoClient::new(io));
        let crypto = PageCrypto::new(keys, client.clone(), pool.clone());
        let mut engine = PageCryptoEngine::new(CryptoRuntime::shared(
            share.clone(),
            0,
            racer_io::WorkerCtx::host(),
        ));
        let scope = RequestScope::host(
            RequestId([14; 16]),
            std::time::Instant::now() + std::time::Duration::from_secs(10),
        )
        .unwrap();
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        let mut future = crypto.encrypt(
            page,
            racer_wire::object::PageSize::DEFAULT,
            pool.plaintext(
                admission
                    .reserve(Some(&cache), ResourceClass::Plaintext, 3000)
                    .unwrap(),
                3000,
            )
            .unwrap(),
            admission
                .reserve(Some(&cache), ResourceClass::Ciphertext, 3016)
                .unwrap(),
            &scope,
        );
        assert!(future.as_mut().poll(&mut cx).is_pending());
        // Helper B takes the lane's only job, then the I/O side closes
        // submissions before B publishes the completion.
        let mut cursor = 0;
        let (source, job) = share.take(&mut cursor).unwrap().unwrap();
        client.port.close_submissions().unwrap();
        // Coordinate the interleaving: A runs its take while B holds the slot,
        // so A skips the lane without recording the closure.
        let slot = share.slot(source);
        assert!(share.take(&mut cursor).unwrap().is_none());
        drop(slot);
        // B publishes the last completion after A's take. finish does not wake
        // a drain because only take has recorded closure so far.
        share.finish(source, PageCryptoEngine::process(job, engine.ctx()));
        assert!(!share.slot(source).as_ref().unwrap().closed);
        assert!(
            share.has_backlog(),
            "the unrecorded closure must schedule A's idle recheck"
        );
        // A's next turn records the closure and the share drains.
        engine.poll_budgeted(&mut cx, 1).unwrap();
        assert!(engine.is_drained());
        assert!(!share.has_backlog());
        client.poll_budgeted(2).unwrap();
        assert!(matches!(future.as_mut().poll(&mut cx), Poll::Ready(Ok(_))));
    }
    /// The last awake helper must not park after skipping a contended lane
    /// slot with a queued job. Its idle recheck reports backlog, and its next
    /// turn after the holder releases takes the job and completes it.
    #[test]
    fn contended_lane_slot_does_not_park_last_helper() {
        use crate::admission::AdmissionPolicy;
        use crate::memory::BufferPool;
        let env = racer_io::Env::host();
        let keys = Rc::new(crate::test_support::security::keys(&env));
        let page = envelope().page;
        let cache = page.version.object.cache.clone();
        let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
            crate::test_support::cluster::config(false).limits,
        )));
        let pool = BufferPool::new(admission.clone());
        let share = CryptoShare::new(1);
        let (io, port) = pair(WorkerId(0), 1, NonZeroUsize::new(4).unwrap());
        share.install(0, port);
        let client = Rc::new(CryptoClient::new(io));
        let crypto = PageCrypto::new(keys, client.clone(), pool.clone());
        let mut engine = PageCryptoEngine::new(CryptoRuntime::shared(
            share.clone(),
            0,
            racer_io::WorkerCtx::host(),
        ));
        let scope = RequestScope::host(
            RequestId([11; 16]),
            std::time::Instant::now() + std::time::Duration::from_secs(10),
        )
        .unwrap();
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        let mut future = crypto.encrypt(
            page,
            racer_wire::object::PageSize::DEFAULT,
            pool.plaintext(
                admission
                    .reserve(Some(&cache), ResourceClass::Plaintext, 3000)
                    .unwrap(),
                3000,
            )
            .unwrap(),
            admission
                .reserve(Some(&cache), ResourceClass::Ciphertext, 3016)
                .unwrap(),
            &scope,
        );
        assert!(future.as_mut().poll(&mut cx).is_pending());
        // Hold the lane as a helper briefly does while publishing a completion,
        // so this helper's turn skips the only lane and finds no job.
        let slot = share.slot(0);
        let mut cursor = 0;
        assert!(share.take(&mut cursor).unwrap().is_none());
        // The idle recheck must schedule a retry instead of parking the helper
        // while the queued job waits behind the held slot.
        assert!(share.has_backlog());
        drop(slot);
        // The next turn takes the job and publishes its completion.
        engine.poll_budgeted(&mut cx, 1).unwrap();
        client.poll_budgeted(2).unwrap();
        assert!(matches!(future.as_mut().poll(&mut cx), Poll::Ready(Ok(_))));
    }
    /// A poisoned lane slot still reports and takes its queued work, so a
    /// panic under the slot lock neither strands the queue nor spins a helper.
    #[test]
    fn poisoned_lane_slot_still_reports_and_takes_backlog() {
        use crate::admission::AdmissionPolicy;
        use crate::memory::BufferPool;
        let env = racer_io::Env::host();
        let keys = Rc::new(crate::test_support::security::keys(&env));
        let page = envelope().page;
        let cache = page.version.object.cache.clone();
        let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
            crate::test_support::cluster::config(false).limits,
        )));
        let pool = BufferPool::new(admission.clone());
        let share = CryptoShare::new(1);
        let (io, port) = pair(WorkerId(0), 1, NonZeroUsize::new(4).unwrap());
        share.install(0, port);
        let client = Rc::new(CryptoClient::new(io));
        let crypto = PageCrypto::new(keys, client.clone(), pool.clone());
        let mut engine = PageCryptoEngine::new(CryptoRuntime::shared(
            share.clone(),
            0,
            racer_io::WorkerCtx::host(),
        ));
        let scope = RequestScope::host(
            RequestId([12; 16]),
            std::time::Instant::now() + std::time::Duration::from_secs(10),
        )
        .unwrap();
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        let mut future = crypto.encrypt(
            page,
            racer_wire::object::PageSize::DEFAULT,
            pool.plaintext(
                admission
                    .reserve(Some(&cache), ResourceClass::Plaintext, 3000)
                    .unwrap(),
                3000,
            )
            .unwrap(),
            admission
                .reserve(Some(&cache), ResourceClass::Ciphertext, 3016)
                .unwrap(),
            &scope,
        );
        assert!(future.as_mut().poll(&mut cx).is_pending());
        // A panic under the slot lock poisons it, as a panicking holder does.
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _slot = share.slot(0);
            panic!("poison the crypto lane slot");
        }));
        assert!(poisoned.is_err());
        assert!(share.has_backlog());
        engine.poll_budgeted(&mut cx, 1).unwrap();
        client.poll_budgeted(2).unwrap();
        assert!(matches!(future.as_mut().poll(&mut cx), Poll::Ready(Ok(_))));
    }
    /// A deferred completion is retried at the start of any helper's turn,
    /// including one that never took the job.
    #[test]
    fn deferred_completion_is_published_by_another_helper() {
        use crate::admission::AdmissionPolicy;
        use crate::memory::BufferPool;
        let env = racer_io::Env::host();
        let keys = Rc::new(crate::test_support::security::keys(&env));
        let page = envelope().page;
        let cache = page.version.object.cache.clone();
        let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
            crate::test_support::cluster::config(false).limits,
        )));
        let pool = BufferPool::new(admission.clone());
        let share = CryptoShare::new(1);
        let (io, port) = pair(WorkerId(0), 1, NonZeroUsize::new(4).unwrap());
        share.install(0, port);
        let client = Rc::new(CryptoClient::new(io));
        let crypto = PageCrypto::new(keys, client.clone(), pool.clone());
        let mut engines = (0..2)
            .map(|helper| {
                PageCryptoEngine::new(CryptoRuntime::shared(
                    share.clone(),
                    helper,
                    racer_io::WorkerCtx::host(),
                ))
            })
            .collect::<Vec<_>>();
        let scope = RequestScope::host(
            RequestId([6; 16]),
            std::time::Instant::now() + std::time::Duration::from_secs(10),
        )
        .unwrap();
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        let plaintext = pool
            .plaintext(
                admission
                    .reserve(Some(&cache), ResourceClass::Plaintext, 3000)
                    .unwrap(),
                3000,
            )
            .unwrap();
        let reservation = admission
            .reserve(Some(&cache), ResourceClass::Ciphertext, 3016)
            .unwrap();
        let mut future = crypto.encrypt(
            page,
            racer_wire::object::PageSize::DEFAULT,
            plaintext,
            reservation,
            &scope,
        );
        assert!(future.as_mut().poll(&mut cx).is_pending());
        let mut cursor = 0;
        let (source, job) = share.take(&mut cursor).unwrap().unwrap();
        let completion = PageCryptoEngine::process(job, engines[0].ctx());
        {
            // Model a failed publication: the completion waits in the lane
            // queue with its in-flight count already released.
            let mut slot = share.slot(source);
            let shared = slot.as_mut().unwrap();
            shared.in_flight -= 1;
            shared.deferred.push_back(completion);
        }
        engines[1].poll_budgeted(&mut cx, 1).unwrap();
        client.poll_budgeted(2).unwrap();
        assert!(matches!(future.as_mut().poll(&mut cx), Poll::Ready(Ok(_))));
    }
    /// Counts wakes for tests that park a helper and expect a recheck.
    struct WakeCount(std::sync::atomic::AtomicUsize);
    impl futures::task::ArcWake for WakeCount {
        fn wake_by_ref(this: &Arc<Self>) {
            this.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    /// A lane client may disappear while its job runs. The undeliverable
    /// completion is dropped, the helper still runs the other lane, and the
    /// closed lane drains without a permanently deferred completion.
    #[test]
    fn dead_lane_completion_does_not_block_other_lanes() {
        use crate::admission::AdmissionPolicy;
        use crate::memory::BufferPool;
        let env = racer_io::Env::host();
        let keys = Rc::new(crate::test_support::security::keys(&env));
        let page = envelope().page;
        let cache = page.version.object.cache.clone();
        let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
            crate::test_support::cluster::config(false).limits,
        )));
        let pool = BufferPool::new(admission.clone());
        let share = CryptoShare::new(2);
        let (io_a, port_a) = pair(WorkerId(0), 1, NonZeroUsize::new(4).unwrap());
        let (io_b, port_b) = pair(WorkerId(1), 1, NonZeroUsize::new(4).unwrap());
        share.install(0, port_a);
        share.install(1, port_b);
        let client_a = Rc::new(CryptoClient::new(io_a));
        let client_b = Rc::new(CryptoClient::new(io_b));
        let crypto_a = PageCrypto::new(keys.clone(), client_a.clone(), pool.clone());
        let crypto_b = PageCrypto::new(keys, client_b.clone(), pool.clone());
        let mut engine = PageCryptoEngine::new(CryptoRuntime::shared(
            share.clone(),
            0,
            racer_io::WorkerCtx::host(),
        ));
        let scope = RequestScope::host(
            RequestId([7; 16]),
            std::time::Instant::now() + std::time::Duration::from_secs(10),
        )
        .unwrap();
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        let mut future_a = crypto_a.encrypt(
            page.clone(),
            racer_wire::object::PageSize::DEFAULT,
            pool.plaintext(
                admission
                    .reserve(Some(&cache), ResourceClass::Plaintext, 3000)
                    .unwrap(),
                3000,
            )
            .unwrap(),
            admission
                .reserve(Some(&cache), ResourceClass::Ciphertext, 3016)
                .unwrap(),
            &scope,
        );
        assert!(future_a.as_mut().poll(&mut cx).is_pending());
        let mut cursor = 0;
        let (source_a, job_a) = share.take(&mut cursor).unwrap().unwrap();
        assert_eq!(source_a, 0);
        drop(future_a);
        drop(crypto_a);
        drop(client_a);
        // The helper sees lane A closed and parks while A's job is in flight.
        let idle = Arc::new(WakeCount(std::sync::atomic::AtomicUsize::new(0)));
        let idle_waker = futures::task::waker(idle.clone());
        engine
            .poll_budgeted(&mut Context::from_waker(&idle_waker), 1)
            .unwrap();
        assert!(share.slot(0).as_ref().unwrap().closed);
        assert!(!engine.is_drained());
        assert_eq!(idle.0.load(Ordering::SeqCst), 0);
        share.finish(source_a, PageCryptoEngine::process(job_a, engine.ctx()));
        // Dropping the completion drains the closed lane and wakes the helper.
        {
            let mut slot = share.slot(0);
            let shared = slot.as_mut().unwrap();
            assert_eq!(shared.in_flight, 0);
            assert!(shared.deferred.is_empty());
        }
        assert_eq!(idle.0.load(Ordering::SeqCst), 1);
        // Lane B still takes and completes work on the same helper.
        let mut future_b = crypto_b.encrypt(
            page.clone(),
            racer_wire::object::PageSize::DEFAULT,
            pool.plaintext(
                admission
                    .reserve(Some(&cache), ResourceClass::Plaintext, 3010)
                    .unwrap(),
                3010,
            )
            .unwrap(),
            admission
                .reserve(Some(&cache), ResourceClass::Ciphertext, 3026)
                .unwrap(),
            &scope,
        );
        assert!(future_b.as_mut().poll(&mut cx).is_pending());
        engine.poll_budgeted(&mut cx, 1).unwrap();
        client_b.poll_budgeted(2).unwrap();
        assert!(matches!(
            future_b.as_mut().poll(&mut cx),
            Poll::Ready(Ok(_))
        ));
        drop(future_b);
        client_b.port.close_submissions().unwrap();
        engine.poll_budgeted(&mut cx, 1).unwrap();
        assert!(engine.is_drained());
    }
    /// A dead lane's deferred completion is dropped, not returned as an error,
    /// so a later lane's deferred completion is still published.
    #[test]
    fn retry_deferred_skips_dead_lane_and_publishes_healthy_lane() {
        use crate::admission::AdmissionPolicy;
        use crate::memory::BufferPool;
        let env = racer_io::Env::host();
        let keys = Rc::new(crate::test_support::security::keys(&env));
        let page = envelope().page;
        let cache = page.version.object.cache.clone();
        let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
            crate::test_support::cluster::config(false).limits,
        )));
        let pool = BufferPool::new(admission.clone());
        let share = CryptoShare::new(2);
        let (io_a, port_a) = pair(WorkerId(0), 1, NonZeroUsize::new(4).unwrap());
        let (io_b, port_b) = pair(WorkerId(1), 1, NonZeroUsize::new(4).unwrap());
        share.install(0, port_a);
        share.install(1, port_b);
        let client_a = Rc::new(CryptoClient::new(io_a));
        let client_b = Rc::new(CryptoClient::new(io_b));
        let crypto_a = PageCrypto::new(keys.clone(), client_a.clone(), pool.clone());
        let crypto_b = PageCrypto::new(keys, client_b.clone(), pool.clone());
        let ctx = racer_io::WorkerCtx::host();
        let scope = RequestScope::host(
            RequestId([8; 16]),
            std::time::Instant::now() + std::time::Duration::from_secs(10),
        )
        .unwrap();
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        let mut future_a = crypto_a.encrypt(
            page.clone(),
            racer_wire::object::PageSize::DEFAULT,
            pool.plaintext(
                admission
                    .reserve(Some(&cache), ResourceClass::Plaintext, 3000)
                    .unwrap(),
                3000,
            )
            .unwrap(),
            admission
                .reserve(Some(&cache), ResourceClass::Ciphertext, 3016)
                .unwrap(),
            &scope,
        );
        assert!(future_a.as_mut().poll(&mut cx).is_pending());
        let mut cursor = 0;
        let (source_a, job_a) = share.take(&mut cursor).unwrap().unwrap();
        assert_eq!(source_a, 0);
        drop(future_a);
        drop(crypto_a);
        drop(client_a);
        let completion_a = PageCryptoEngine::process(job_a, &ctx);
        {
            // Model a completion left behind by the dead lane's client.
            let mut slot = share.slot(0);
            let shared = slot.as_mut().unwrap();
            shared.in_flight -= 1;
            shared.deferred.push_back(completion_a);
        }
        // A helper turn records lane A's closure while its completion waits.
        assert!(share.take(&mut cursor).unwrap().is_none());
        assert!(share.slot(0).as_ref().unwrap().closed);
        let mut future_b = crypto_b.encrypt(
            page.clone(),
            racer_wire::object::PageSize::DEFAULT,
            pool.plaintext(
                admission
                    .reserve(Some(&cache), ResourceClass::Plaintext, 3010)
                    .unwrap(),
                3010,
            )
            .unwrap(),
            admission
                .reserve(Some(&cache), ResourceClass::Ciphertext, 3026)
                .unwrap(),
            &scope,
        );
        assert!(future_b.as_mut().poll(&mut cx).is_pending());
        let (source_b, job_b) = share.take(&mut cursor).unwrap().unwrap();
        assert_eq!(source_b, 1);
        let completion_b = PageCryptoEngine::process(job_b, &ctx);
        {
            // A full completion ring deferred this deliverable completion.
            let mut slot = share.slot(1);
            let shared = slot.as_mut().unwrap();
            shared.in_flight -= 1;
            shared.deferred.push_back(completion_b);
        }
        let idle = Arc::new(WakeCount(std::sync::atomic::AtomicUsize::new(0)));
        share.set_idle(7, &futures::task::waker(idle.clone()));
        share.retry_deferred();
        assert!(share.slot(0).as_ref().unwrap().deferred.is_empty());
        assert!(share.slot(1).as_ref().unwrap().deferred.is_empty());
        // Dropping the dead lane's completion wakes the draining helper.
        assert!(idle.0.load(Ordering::SeqCst) > 0);
        client_b.poll_budgeted(2).unwrap();
        assert!(matches!(
            future_b.as_mut().poll(&mut cx),
            Poll::Ready(Ok(_))
        ));
    }
    /// Only a full completions ring is retried. A stale handoff or closed
    /// completion channel drops the completion instead of deferring forever.
    #[test]
    fn publication_failure_classification() {
        use racer_io::xthread::offload::Error as OffloadError;
        assert!(transient_publication(OffloadError::Runtime(
            racer_io::Error::Overloaded
        )));
        assert!(!transient_publication(OffloadError::Stale));
        assert!(!transient_publication(OffloadError::Runtime(
            racer_io::Error::Unavailable
        )));
    }
    #[test]
    fn encryption_preserves_staging_and_charges_on_failure() {
        use crate::admission::AdmissionPolicy;
        use crate::memory::BufferPool;
        use crate::security::CryptoId;
        use crate::security::pair;
        let env = racer_io::Env::host();
        let keys = crate::test_support::security::keys(&env);
        let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
            crate::test_support::cluster::config(false).limits,
        )));
        let pool = BufferPool::new(admission.clone());
        let page = envelope().page;
        let cache = &page.version.object.cache;
        let (io, port) = pair(WorkerId(0), 1, std::num::NonZeroUsize::new(1).unwrap());
        let mut engine =
            PageCryptoEngine::new(CryptoRuntime::new(port, racer_io::WorkerCtx::host()));
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        let mut nonces = std::collections::HashSet::new();
        for sequence in 1..=5 {
            let canceled = sequence == 3;
            let undersized = sequence == 4;
            let wrong_cache = sequence == 5;
            let staging_cache = if wrong_cache {
                CacheId(crate::test_support::security::NODE.into())
            } else {
                cache.clone()
            };
            let mut plaintext = pool
                .plaintext(
                    admission
                        .reserve(Some(&staging_cache), ResourceClass::Plaintext, 5)
                        .unwrap(),
                    5,
                )
                .unwrap();
            plaintext.bytes_mut().unwrap().copy_from_slice(b"hello");
            let pointer = plaintext.bytes().unwrap().as_ptr();
            let ciphertext = admission
                .reserve(
                    Some(cache),
                    ResourceClass::Ciphertext,
                    if undersized { 20 } else { 21 },
                )
                .unwrap();
            let scope = RequestScope::host(
                RequestId([1; 16]),
                std::time::Instant::now() + std::time::Duration::from_secs(10),
            )
            .unwrap();
            if canceled {
                scope.cancel().unwrap();
            }
            let id = CryptoId {
                worker: WorkerId(0),
                generation: 1,
                sequence,
            };
            let Poll::Ready(Ok(permit)) = io.poll_reserve(&mut cx, id) else {
                panic!("reserve");
            };
            assert!(
                io.try_submit(permit.job(
                    CryptoInput::Encrypt {
                        page_size: racer_wire::object::PageSize::DEFAULT,
                        page: page.clone(),
                        plaintext,
                        ciphertext: crate::memory::fixture_encrypt_output(&admission, ciphertext)
                    },
                    keys.active(cache, KeyPurpose::Page).unwrap(),
                    scope
                ))
                .is_ok()
            );
            engine
                .poll_budgeted(&mut Context::from_waker(futures::task::noop_waker_ref()), 1)
                .unwrap();
            let Poll::Ready(Ok(Some(completion))) = io.poll_completion(&mut cx) else {
                panic!("completion");
            };
            match &completion.outcome {
                CryptoOutcome::Completed(CryptoOutput::Encrypted(clear, cipher)) => {
                    assert!(sequence <= 2);
                    assert_eq!(clear.bytes().as_ptr(), pointer);
                    assert_eq!(clear.bytes(), b"hello");
                    assert!(nonces.insert(cipher.envelope().nonce.0));
                    let mut decrypted = vec![0; cipher.envelope().plaintext_length as usize];
                    racer_crypto::open(
                        &crate::test_support::test_vector([7; 32]),
                        &cipher.envelope().nonce.0,
                        &page_aad(cipher.envelope()).unwrap(),
                        cipher.bytes(),
                        &mut decrypted,
                    )
                    .unwrap();
                    assert_eq!(decrypted, b"hello");
                }
                CryptoOutcome::Failed {
                    input:
                        CryptoInput::Encrypt {
                            plaintext,
                            ciphertext,
                            ..
                        },
                    error,
                } => {
                    assert_eq!(
                        *error,
                        if canceled {
                            Error::Canceled
                        } else {
                            Error::InvalidConfiguration
                        }
                    );
                    assert_eq!(plaintext.bytes().unwrap().as_ptr(), pointer);
                    assert_eq!(plaintext.bytes().unwrap(), b"hello");
                    assert_eq!(ciphertext.len(), if undersized { 20 } else { 21 });
                }
                _ => panic!("wrong outcome"),
            }
            assert!(
                io.poll_reserve(
                    &mut cx,
                    CryptoId {
                        sequence: sequence + 1,
                        ..id
                    }
                )
                .is_pending()
            );
            assert_eq!(admission.used(ResourceClass::Plaintext), 4096);
            drop(completion);
            assert_eq!(admission.used(ResourceClass::Plaintext), 0);
            assert_eq!(admission.used(ResourceClass::Ciphertext), 0);
        }
    }
    #[test]
    fn drain_reschedules_after_a_full_quantum() {
        use crate::admission::AdmissionPolicy;
        use crate::security::CryptoId;
        use crate::security::pair;
        use std::sync::atomic::AtomicUsize;
        use std::sync::atomic::Ordering;
        let env = racer_io::Env::host();
        struct WakeCount(AtomicUsize);
        impl std::task::Wake for WakeCount {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
            fn wake_by_ref(self: &Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let keys = crate::test_support::security::keys(&env);
        let admission = flow_control::Quotas::new(AdmissionPolicy::new(
            crate::test_support::cluster::config(false).limits,
        ));
        let descriptor = envelope();
        let cache = &descriptor.page.version.object.cache;
        let scope = RequestScope::host(
            RequestId([1; 16]),
            std::time::Instant::now() + std::time::Duration::from_secs(10),
        )
        .unwrap();
        let (io, port) = pair(WorkerId(0), 1, std::num::NonZeroUsize::new(9).unwrap());
        let wake = Arc::new(WakeCount(AtomicUsize::new(0)));
        let waker = std::task::Waker::from(wake.clone());
        let mut cx = Context::from_waker(&waker);
        let mut engine =
            PageCryptoEngine::new(CryptoRuntime::new(port, racer_io::WorkerCtx::host()));
        engine.register_driver(&waker);
        // Budget polling's noop task waker must not replace the runtime driver.
        engine
            .poll_budgeted(&mut Context::from_waker(futures::task::noop_waker_ref()), 1)
            .unwrap();
        for sequence in 1..=9 {
            let job_scope =
                RequestScope::host(RequestId([sequence as u8; 16]), scope.deadline.0).unwrap();
            if sequence % 3 == 2 {
                job_scope.cancel().unwrap();
            }
            let mut bytes = vec![0; 5 + TAG_LEN];
            racer_crypto::seal(
                &crate::test_support::test_vector([7; 32]),
                &descriptor.nonce.0,
                &page_aad(&descriptor).unwrap(),
                b"hello",
                &mut bytes,
            )
            .unwrap();
            if sequence % 3 == 0 {
                bytes[0] ^= 1;
            }
            let Poll::Ready(Ok(permit)) = io.poll_reserve(
                &mut cx,
                CryptoId {
                    worker: WorkerId(0),
                    generation: 1,
                    sequence,
                },
            ) else {
                panic!("reserve");
            };
            let cipher = CiphertextPage {
                pinned: true,
                provenance: None,
                inner: Arc::new(crate::memory::CiphertextBytes {
                    pins: Default::default(),
                    envelope: descriptor.clone(),
                    storage: crate::memory::fixture_ciphertext_storage(
                        &admission,
                        Some(cache),
                        &bytes,
                    ),
                }),
            };
            let input = CryptoInput::Decrypt {
                ciphertext: cipher,
                plaintext: crate::memory::fixture_plaintext(&admission, Some(cache), &[0; 5]),
            };
            assert!(
                io.try_submit(permit.job(
                    input,
                    keys.active(cache, KeyPurpose::Page).unwrap(),
                    job_scope
                ))
                .is_ok()
            );
        }
        io.close_submissions().unwrap();
        assert!(wake.0.swap(0, Ordering::SeqCst) > 0);
        let mut drain = engine.drain(&scope);
        for sequence in 1..=9 {
            assert!(drain.as_mut().poll(&mut cx).is_pending());
            assert!(wake.0.swap(0, Ordering::SeqCst) > 0);
            let Poll::Ready(Ok(Some(completion))) = io.poll_completion(&mut cx) else {
                panic!("one completion per drain poll");
            };
            assert_eq!(completion.id().sequence, sequence);
            match &completion.outcome {
                CryptoOutcome::Completed(CryptoOutput::Decrypted(clear, _)) => {
                    assert_eq!(sequence % 3, 1);
                    assert_eq!(clear.bytes(), b"hello");
                }
                CryptoOutcome::Failed { error, .. } => {
                    assert_eq!(
                        *error,
                        if sequence % 3 == 2 {
                            Error::Canceled
                        } else {
                            Error::CorruptRecord
                        }
                    );
                }
                _ => panic!("unexpected drain completion"),
            }
            assert!(io.poll_completion(&mut cx).is_pending());
            drop(completion);
            assert_eq!(
                admission.used(ResourceClass::Plaintext),
                (9 - sequence) as usize * 4096
            );
        }
        assert!(matches!(drain.as_mut().poll(&mut cx), Poll::Ready(Ok(()))));
        assert_eq!(admission.used(ResourceClass::Plaintext), 0);
    }
}
