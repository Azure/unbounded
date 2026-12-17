//! Bounded control records and canonical JSON for Racer enrollment and publication.
//!
//! This crate owns identities, publications, deltas, keyring records, duplicate
//! rejection, and syntax validation. It does not depend on an executor, transport,
//! placement algorithm, or application. Callers own installation, persistence,
//! accepted control cursors, and mapping payload-free failures to their errors.
//!
//! Key bundles transfer into `racer_crypto::identity` for certificate validation
//! and purpose-bound leases. Wire key material is private and deliberately
//! non-Debug. [`CacheEncryptionKey::into_installation`] returns a zeroizing secret
//! owner; the source record also wipes on drop. Encoded bundles still contain
//! secrets, so callers must protect the returned bytes. Key IDs reject zero
//! generations as a syntax error; identity independently validates epoch policy.
//!
//! # Enrollment and application ownership
//!
//! `racer::enrollment` owns durable node-private enrollment, certificate
//! validation, projected token reads, and identity recovery. It uses
//! `racer_io::fs::secure` for bounded descriptor-relative I/O,
//! private access checks, durable replacement, and fencing abandoned attempts.
//! The caller supplies current NIC inventory and shares, persists NIC reservations
//! before preparing enrollment, and exclusively owns the identity directory.
//! `racer_crypto::identity::BundleInstaller` owns canonical bundle replay tracking
//! and installation into its keyring; `racer::control::rest` owns reusable REST/TLS.
//!
//! In the full application, publication adapters bind these wire records to the
//! `racer::control` synchronization, immutable publication, retention, and
//! generation-tagged rollout APIs. This crate does not depend on them. Application
//! adapters own placement, cache/resource installation, credential policy, and
//! error classification. Only owned preparation jobs and immutable shared
//! generations cross threads, not worker-local I/O or credentials. Topology
//! projection adapters remain caller-owned under Rust's orphan rules; rail
//! mappings and cache definitions pass through without conversion.
//!
//! Tests consume the canonical interop vectors in `wire/testdata`.
//! Rust owns these checked-in vectors; no Go generator exists, and tests never
//! rewrite them. Change a vector only with a deliberate wire-format change. Run
//! from the repository root:
//!
//! ```sh
//! timeout --signal=TERM --kill-after=10s 300s cargo test --locked --manifest-path cmd/racer/Cargo.toml -p racer-wire
//! ```

pub use codec::*;
pub use definitions::*;
pub use origin::*;
use std::time::Duration;

/// Current control record schema version. Version 3 drops block-device
/// selectors and the published page size.
pub const SCHEMA_VERSION: u32 = 3;

/// Keyring bundle schema version. Version 3 carried the compact key table and
/// decrypt keys. Version 4 carries the cluster CA as the only peer trust
/// root instead of per-seat issuer roots; it is incompatible with version 3
/// (flag day).
pub const KEYRING_SCHEMA_VERSION: u32 = 4;

/// Current incremental publication format version.
pub const DELTA_VERSION: u32 = 3;

/// Enrollment endpoint for a new node identity.
pub const BOOTSTRAP_PATH: &str = "/v1/bootstrap";

/// Full or incremental publication endpoint.
pub const SNAPSHOT_PATH: &str = "/v1/snapshot";

/// Key epoch distribution endpoint.
pub const KEYRING_PATH: &str = "/v1/keyring";

/// Snapshot request header carrying the content hash of the client's
/// retained delta base.
pub const DELTA_BASE_HEADER: &str = "X-Racer-Delta-Base";

/// Projected bearer token audience used by control callers.
pub const TOKEN_AUDIENCE: &str = "racer-control";

/// Maximum encoded enrollment request or response size.
pub const MAX_ENROLLMENT_BYTES: usize = 64 * 1024;

/// Maximum encoded keyring bundle size. Sized so that at least 900 caches
/// with the default seven retained page keys, a prepared rotation, and
/// [`MAX_BUNDLE_ROOTS`] roots of [`MAX_ROOT_DER_BYTES`] fit.
pub const MAX_BUNDLE_BYTES: usize = 768 * 1024;

/// Most peer trust roots an authority puts in one bundle.
pub const MAX_BUNDLE_ROOTS: usize = 32;

/// Largest root certificate DER an authority accepts into a bundle.
pub const MAX_ROOT_DER_BYTES: usize = 2048;

/// Upper bound of readable page keys per cache (the active key plus decrypt
/// keys). The authority's retention setting must not exceed it.
pub const MAX_RETAINED_PAGE_KEYS: usize = 16;

/// Most keys one cache can have in a bundle: retained page keys, one
/// prepared page key, and one active plus one prepared origin key.
pub const MAX_KEYS_PER_CACHE: usize = MAX_RETAINED_PAGE_KEYS + 3;

/// Bytes of one key record in the compact key table.
pub const KEY_RECORD_BYTES: usize = 16 + 32 + 1;

/// Bytes of one cache group header in the compact key table.
pub const KEY_GROUP_HEADER_BYTES: usize = 16 + 1;

/// Upper bound on keys in any bundle that fits [`MAX_BUNDLE_BYTES`].
pub const MAX_BUNDLE_KEYS: usize = MAX_BUNDLE_BYTES / KEY_RECORD_BYTES;

/// Maximum encoded publication size.
pub const MAX_PUBLICATION_BYTES: usize = 64 * 1024 * 1024;

/// Maximum members accepted in one publication.
pub const MAX_MEMBERS: usize = 100_000;

/// Recommended long-poll wait interval.
pub const POLL_WAIT: Duration = Duration::from_secs(30);

/// Lower bound for caller retry backoff.
pub const RETRY_MIN: Duration = Duration::from_secs(1);

/// Upper bound for caller retry backoff.
pub const RETRY_MAX: Duration = Duration::from_secs(30);

/// Requested lifetime for an enrolled node certificate.
pub const CERTIFICATE_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);

/// Recommended age at which callers renew node certificates.
pub const RENEW_AFTER: Duration = Duration::from_secs(16 * 60 * 60);

/// Default member weight for local enrollment requests.
pub const DEFAULT_SHARES: u32 = 4;

/// Cache priority the controller publishes for a ClusterCache without spec.priority.
pub const DEFAULT_PRIORITY: u16 = 500;

/// Highest valid cache priority. The lowest is 0.
pub const MAX_PRIORITY: u16 = 1000;

/// Maximum prefixes allowed in one [`PrefillDefinition`].
pub const MAX_PREFILL_PREFIXES: usize = 64;

/// Maximum UTF-8 byte length of a single prefill key prefix.
pub const MAX_PREFILL_PREFIX_BYTES: usize = 1024;

/// Monotonic publication cursor within a cluster.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct PublicationSequence(pub u64);

/// Monotonic generation identifying a complete keyring bundle.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct BundleGeneration(pub u64);

/// Canonical UUID for response correlation, not a durable receipt ID.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EnrollmentId(pub String);

/// Request a publication newer than an optional accepted cursor.
pub struct SnapshotRequest {
    pub after: Option<PublicationSequence>,
}

/// A newer publication or confirmation that the current cursor is unchanged.
pub enum SnapshotResponse {
    Updated(Publication),

    Unchanged,
}

/// Complete membership and cache configuration at one publication cursor.
#[derive(Clone)]
pub struct Publication {
    pub schema_version: u32,

    pub cluster: ClusterId,

    pub sequence: PublicationSequence,

    pub membership_version: MembershipVersion,

    pub members: Vec<Member>,

    pub caches: Vec<CacheDefinition>,

    /// Node pools of the catalog's caches. Each cache is in exactly one pool.
    pub pools: Vec<Pool>,

    /// Active cache pre-fill specifications bound to catalog caches.
    pub prefills: Vec<PrefillDefinition>,
}

impl Publication {
    /// Replace the pools with one default pool holding every cache.
    pub fn with_default_pool(mut self) -> Self {
        self.pools = default_pools(&self.caches);
        self
    }
}

/// One default pool holding every cache, ranked by the highest cache
/// priority, or no pools for an empty catalog.
pub fn default_pools(caches: &[CacheDefinition]) -> Vec<Pool> {
    if caches.is_empty() {
        return Vec::new();
    }
    let mut ids: Vec<CacheId> = caches.iter().map(|c| c.id.clone()).collect();
    ids.sort();
    vec![Pool {
        id: PoolId::default_pool(),
        rank: caches
            .iter()
            .map(|c| u64::from(c.priority))
            .max()
            .unwrap_or(0),
        members: None,
        caches: ids,
    }]
}

/// The transport supplies the projected bearer token, never a DTO or diagnostic.
#[derive(Clone)]
pub struct EnrollmentRequest {
    pub shares: u32,

    pub rdma_nics: Vec<RailMapping>,

    pub schema_version: u32,

    pub cluster: ClusterId,

    pub enrollment: EnrollmentId,

    pub csr_der: Vec<u8>,
}

/// Assigned node identity and certificate chain correlated to an enrollment.
#[derive(Clone)]
pub struct EnrollmentResponse {
    pub schema_version: u32,

    pub cluster: ClusterId,

    pub node: NodeId,

    pub enrollment: EnrollmentId,

    pub certificate_chain: Vec<Vec<u8>>,
}

/// Immutable use assigned to a cache encryption key.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CacheKeyPurpose {
    Page,

    OriginCredentials,
}

/// Whether a key is staged for future use, currently active, or kept only
/// to read pages sealed before the last rotations.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CacheKeyState {
    Prepared,

    Active,

    /// Readable, never used to seal. Only page keys enter this state.
    Decrypt,
}

/// Cache, epoch ID, and purpose bound to one secret.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CacheKeyRef {
    pub cache: CacheId,

    pub id: KeyId,

    pub purpose: CacheKeyPurpose,
}

/// Deliberately non-Debug; staged key material is wiped on drop.
///
/// ```compile_fail
/// fn diagnostic(key: racer_wire::control::CacheEncryptionKey) {
///     println!("{key:?}");
/// }
/// ```
/// ```compile_fail
/// fn expose(key: racer_wire::control::CacheEncryptionKey) -> [u8; 32] {
///     key.material
/// }
/// ```
/// ```compile_fail
/// fn transfer_twice(key: racer_wire::control::CacheEncryptionKey) {
///     let _first = key.into_installation();
///     let _second = key.into_installation();
/// }
/// ```
#[derive(Clone)]
pub struct CacheEncryptionKey {
    pub key: CacheKeyRef,

    pub state: CacheKeyState,

    material: [u8; 32],
}

impl CacheEncryptionKey {
    /// Accept secret ownership without exposing a borrowed raw-key accessor.
    pub fn new(
        key: CacheKeyRef,
        state: CacheKeyState,
        material: zeroize::Zeroizing<[u8; 32]>,
    ) -> Self {
        Self {
            key,
            state,
            material: *material,
        }
    }

    /// Consume the wire record when transferring to the identity component's installer.
    /// Both the source record and returned secret owner wipe their storage on drop.
    pub fn into_installation(self) -> (CacheKeyRef, CacheKeyState, zeroize::Zeroizing<[u8; 32]>) {
        (
            self.key.clone(),
            self.state,
            zeroize::Zeroizing::new(self.material),
        )
    }
}

impl PartialEq for CacheEncryptionKey {
    /// Compare reference, state, and material without exposing it.
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && self.state == other.state && self.material == other.material
    }
}

impl Eq for CacheEncryptionKey {}

impl Drop for CacheEncryptionKey {
    /// Wipe the source secret even after transferring a zeroizing copy.
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.material.zeroize();
    }
}

#[cfg(test)]
mod shared_metadata_tests {
    #[test]
    fn shared_member_metadata_contract_keeps_identity_policy_separate() {
        for endpoint in ["0.0.0.0:80", "[ff02::1]:80", "192.0.2.1:65535"] {
            validate_member_metadata(endpoint, "West_1").unwrap();
        }
        for (endpoint, site) in [
            ("host:80", ""),
            ("127.0.0.1:0", ""),
            ("[fe80::1%3]:80", ""),
            ("127.0.0.1:80", "bad/site"),
        ] {
            assert_eq!(
                validate_member_metadata(endpoint, site),
                Err(Error::InvalidRequest)
            );
        }
        let nic = RailMapping {
            device: "β\t fabric".into(),
            port: 1,
            rail: RailId(7),
            gid: None,
            numa_node: Some(u32::MAX as usize),
        };
        let mut rails = vec![
            nic.clone(),
            RailMapping {
                port: 2,
                ..nic.clone()
            },
        ];
        normalize_rails(&mut rails).unwrap();
        assert_eq!(rails[0].port, 1);
        assert_eq!(
            normalize_rails(&mut vec![nic.clone(); 65]),
            Err(Error::Overloaded)
        );
        assert_eq!(
            normalize_rails(&mut [nic.clone(), nic]),
            Err(Error::InvalidRequest)
        );
        rails[0].device.push('\n');
        assert_eq!(normalize_rails(&mut rails), Err(Error::InvalidRequest));
    }

    #[test]
    fn protocol_failure_status_table_is_exact() {
        use super::ProtocolFailure::*;
        for (failure, status) in [
            (InvalidRequest, 400),
            (Unauthenticated, 401),
            (Forbidden, 403),
            (Conflict, 409),
            (TooLarge, 413),
            (UnsupportedVersion, 426),
            (Overloaded, 429),
            (Unavailable, 503),
        ] {
            assert_eq!(failure.status(), status);
        }
    }

    use super::*;

    #[test]
    fn consuming_key_transfer_preserves_identity_and_zeroizing_ownership() {
        let reference = CacheKeyRef {
            cache: CacheId("11111111-1111-4111-8111-111111111111".into()),
            id: KeyId::from_generation(1, 7).unwrap(),
            purpose: CacheKeyPurpose::Page,
        };
        let key = CacheEncryptionKey::new(
            reference.clone(),
            CacheKeyState::Active,
            zeroize::Zeroizing::new([0xa7; 32]),
        );
        let (actual, state, material): (_, _, zeroize::Zeroizing<[u8; 32]>) =
            key.into_installation();
        assert_eq!(actual, reference);
        assert_eq!(state, CacheKeyState::Active);
        assert_eq!(*material, [0xa7; 32]);
        assert_eq!(KeyId::from_generation(0, 7), Err(Error::InvalidRequest));
    }
}
/// Missing keys request retirement; no node certificates or private keys.
#[derive(Clone)]
pub struct KeyringBundle {
    pub schema_version: u32,

    pub cluster: ClusterId,

    pub generation: BundleGeneration,

    pub peer_trust_roots: Vec<Vec<u8>>,

    pub cache_keys: Vec<CacheEncryptionKey>,
}

/// Stable error codes exchanged with control callers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProtocolFailure {
    InvalidRequest,

    Unauthenticated,

    Forbidden,

    Conflict,

    TooLarge,

    UnsupportedVersion,

    Overloaded,

    Unavailable,
}

impl ProtocolFailure {
    /// Standard HTTP status for the bounded control failure contract.
    pub const fn status(self) -> u16 {
        match self {
            Self::InvalidRequest => 400,
            Self::Unauthenticated => 401,
            Self::Forbidden => 403,
            Self::Conflict => 409,
            Self::TooLarge => 413,
            Self::UnsupportedVersion => 426,
            Self::Overloaded => 429,
            Self::Unavailable => 503,
        }
    }
}

/// Payload-free control error response.
pub struct ErrorResponse {
    pub code: ProtocolFailure,
}

/// Pure identities, records, and syntax validation without runtime policy.
/// One control seat endpoint and the CA its serving certificate must chain to.
///
/// Discovery publishes these from coordination state. The server
/// certificate is verified with WebPKI against `ca` as the only trust
/// anchor, for the IP address in `url`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiscoveredEndpoint {
    /// HTTPS authority without a path, query, or credentials.
    pub url: String,

    /// DER of the cluster CA certificate.
    pub ca: Vec<u8>,

    /// Opaque election generation; a change invalidates pooled connections.
    pub generation: String,
}

/// Shared endpoint set replaced by discovery and read on every checkout.
pub type DiscoveredEndpoints = std::sync::Arc<std::sync::RwLock<Vec<DiscoveredEndpoint>>>;

/// Maximum discovered endpoints considered by one connection attempt.
pub const MAX_DISCOVERED_ENDPOINTS: usize = 16;

mod origin;

mod definitions {
    use std::{collections::HashSet, num::NonZeroU32, path::PathBuf};

    /// A validated wire value or a payload-free contract failure.
    pub type Result<T> = std::result::Result<T, Error>;

    /// Payload-free failures. Applications map these into their own error domain.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum Error {
        InvalidRequest,

        IncompatibleMembership,

        Overloaded,

        Replay,
    }

    impl std::fmt::Display for Error {
        /// Describe only the error category, never the rejected input.
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "{self:?}")
        }
    }

    impl std::error::Error for Error {}

    /// Cluster UUID binding every control record to its authority.
    #[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
    pub struct ClusterId(pub String);

    pub use racer_object_wire::CacheId;

    /// Kubernetes Node UID, not its reusable resource name.
    #[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
    pub struct NodeId(pub String);

    /// Kubernetes CachePrefill UID, not its reusable namespace and name.
    #[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
    pub struct PrefillId(pub String);

    /// Version of the membership portion of a publication.
    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
    pub struct MembershipVersion(pub u64);

    /// Opaque key identity encoding its nonzero creation generation.
    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
    pub struct KeyId(pub [u8; 16]);

    /// Logical network rail shared by one or more physical NIC ports.
    #[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
    pub struct RailId(pub u16);

    /// Physical NIC port and its optional address and NUMA locality.
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct RailMapping {
        pub rail: RailId,

        pub device: String,

        pub port: u8,

        pub gid: Option<[u8; 16]>,

        pub numa_node: Option<usize>,
    }

    /// Wire membership record, deliberately not a placement algorithm input trait.
    #[derive(Clone, Debug)]
    pub struct Member {
        pub node: NodeId,

        pub shares: NonZeroU32,

        pub peer_endpoint: String,

        pub rails: Vec<RailMapping>,

        pub site: String,
    }

    /// Named cache and its canonical client and origin Unix sockets.
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct CacheDefinition {
        pub id: CacheId,

        pub name: String,

        pub client_socket: PathBuf,

        pub origin_socket: PathBuf,

        /// Relative weight, 0 through `MAX_PRIORITY`, for sharing node disk and memory.
        pub priority: u16,

        /// Whether nodes retain this cache's pages and metadata.
        pub mode: CacheMode,

        /// Object origin the dataplane reads directly. None keeps the cache's
        /// origin Unix socket as the only origin.
        pub origin: Option<crate::control::OriginDefinition>,
    }

    /// Published CachePrefill specification bound to an active ClusterCache.
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct PrefillDefinition {
        pub id: PrefillId,

        pub namespace: String,

        pub name: String,

        pub generation: u64,

        pub cache: CacheId,

        /// Sorted, prefix-minimal object key prefixes to fill and pin.
        pub prefixes: Vec<String>,
    }

    /// Pool identity: `default`, or `sel-` and 32 lowercase hexadecimal digits.
    #[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
    pub struct PoolId(pub String);

    impl PoolId {
        /// Spelling of the pool that holds every member.
        pub const DEFAULT: &'static str = "default";

        /// The default pool, which holds every member.
        pub fn default_pool() -> Self {
            Self(Self::DEFAULT.into())
        }

        /// Whether this is the default pool.
        pub fn is_default(&self) -> bool {
            self.0 == Self::DEFAULT
        }

        /// Whether the ID is `default` or `sel-` and 32 lowercase hex digits.
        pub fn valid(&self) -> bool {
            self.is_default()
                || self.0.strip_prefix("sel-").is_some_and(|hex| {
                    hex.len() == 32
                        && hex
                            .bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                })
        }
    }

    /// Members that own the pages of a set of caches.
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct Pool {
        pub id: PoolId,

        /// RDMA ordering, higher first: `(selector ? 1 : 0) << 32 | max cache priority`.
        pub rank: u64,

        /// Strictly increasing indexes into the publication's members sorted by
        /// node ID. `None` means every member and is required for the default pool
        /// and forbidden otherwise.
        pub members: Option<Vec<u32>>,

        /// Caches that use this pool. Never empty.
        pub caches: Vec<CacheId>,
    }

    /// Check pool syntax and that each catalog cache is in exactly one pool.
    pub fn validate_pools(
        pools: &[Pool],
        member_count: usize,
        definitions: &[CacheDefinition],
    ) -> Result<()> {
        let catalog: HashSet<&CacheId> = definitions.iter().map(|d| &d.id).collect();
        let mut ids = HashSet::new();
        let mut seen = HashSet::new();
        for pool in pools {
            if !pool.id.valid()
                || !ids.insert(&pool.id)
                || pool.id.is_default() != pool.members.is_none()
                || pool.caches.is_empty()
            {
                return Err(Error::InvalidRequest);
            }
            if let Some(members) = &pool.members
                && (members.windows(2).any(|w| w[0] >= w[1])
                    || members.last().is_some_and(|m| *m as usize >= member_count))
            {
                return Err(Error::InvalidRequest);
            }
            for cache in &pool.caches {
                if !catalog.contains(cache) || !seen.insert(cache) {
                    return Err(Error::InvalidRequest);
                }
            }
        }
        if seen.len() != catalog.len() {
            return Err(Error::InvalidRequest);
        }
        Ok(())
    }

    /// How a cache treats object data. Only `Cached` retains pages or metadata.
    #[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
    pub enum CacheMode {
        /// Retain pages in memory and on disk under the usual admission policy.
        #[default]
        Cached,

        /// Retain nothing; route each page to its owners, which share one origin
        /// fill among concurrent readers.
        PassthroughPeers,

        /// Retain nothing; each reading node calls its own local origin socket
        /// and never asks peers.
        PassthroughLocal,
    }

    impl CacheMode {
        /// Whether pages and metadata of this cache are never retained.
        pub fn passthrough(self) -> bool {
            self != Self::Cached
        }
    }

    impl KeyId {
        /// Construct an epoch-bound ID with a controller-selected uniqueness suffix.
        pub fn from_generation(generation: u64, suffix: u32) -> Result<Self> {
            if generation == 0 {
                return Err(Error::InvalidRequest);
            }
            let mut bytes = [0; 16];
            bytes[..4].copy_from_slice(b"RKG1");
            bytes[4..12].copy_from_slice(&generation.to_be_bytes());
            bytes[12..].copy_from_slice(&suffix.to_be_bytes());
            Ok(Self(bytes))
        }

        /// Read the nonzero creation generation of an RKG1 ID, not bundle admission policy.
        pub fn generation(self) -> Option<u64> {
            (self.0[..4] == *b"RKG1")
                .then(|| u64::from_be_bytes(self.0[4..12].try_into().expect("generation bytes")))
                .filter(|generation| *generation != 0)
        }
    }

    /// Canonical lowercase UUID syntax only; callers choose nil/version policy.
    pub fn valid_uuid(value: &str) -> bool {
        value.len() == 36
            && value.bytes().enumerate().all(|(i, b)| {
                if matches!(i, 8 | 13 | 18 | 23) {
                    b == b'-'
                } else {
                    b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
                }
            })
    }

    /// Accept an absent site or a bounded ASCII site label.
    pub fn valid_site(value: &str) -> bool {
        value.is_empty()
            || (value.len() <= 63
                && value.as_bytes()[0].is_ascii_alphanumeric()
                && value.as_bytes()[value.len() - 1].is_ascii_alphanumeric()
                && value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')))
    }

    /// Validate a cache name and derive paths that fit Unix socket address limits.
    pub fn canonical_socket_paths(name: &str) -> Result<(PathBuf, PathBuf)> {
        if name.is_empty()
            || name.len() > 253
            || !name.split('.').all(|label| {
                !label.is_empty()
                    && label.len() <= 63
                    && label.bytes().enumerate().all(|(i, b)| {
                        b.is_ascii_lowercase()
                            || b.is_ascii_digit()
                            || b == b'-' && i != 0 && i + 1 != label.len()
                    })
            })
        {
            return Err(Error::InvalidRequest);
        }
        let client = format!("/run/racer/{name}/client/socket");
        let origin = format!("/run/racer/{name}/origin/socket");
        if client.len() > 107 || origin.len() > 107 {
            return Err(Error::InvalidRequest);
        }
        Ok((client.into(), origin.into()))
    }

    /// Reject duplicate cache identities and paths that differ from canonical spelling.
    pub fn validate_definitions(definitions: &[CacheDefinition]) -> Result<()> {
        let mut ids = HashSet::new();
        let mut names = HashSet::new();
        for d in definitions {
            if !crate::control::valid_uuid(&d.id.0)
                || !ids.insert(&d.id)
                || !names.insert(&d.name)
                || d.priority > crate::control::MAX_PRIORITY
            {
                return Err(Error::InvalidRequest);
            }
            if let Some(origin) = &d.origin {
                origin.validate()?;
            }
            let (client, origin) = canonical_socket_paths(&d.name)?;
            // Path equality normalizes separators; the wire requires exact strings.
            if d.client_socket.as_os_str() != client.as_os_str()
                || d.origin_socket.as_os_str() != origin.as_os_str()
            {
                return Err(Error::InvalidRequest);
            }
        }
        Ok(())
    }

    /// Validate a Kubernetes namespace name (DNS-1123 label).
    pub fn valid_resource_namespace(value: &str) -> bool {
        !value.is_empty()
            && value.len() <= 63
            && value.bytes().enumerate().all(|(i, b)| {
                b.is_ascii_lowercase()
                    || b.is_ascii_digit()
                    || (b == b'-' && i != 0 && i + 1 != value.len())
            })
    }

    /// Validate a Kubernetes object name (DNS-1123 subdomain).
    pub fn valid_resource_name(value: &str) -> bool {
        !value.is_empty()
            && value.len() <= 253
            && value.split('.').all(|part| {
                !part.is_empty()
                    && part.bytes().enumerate().all(|(i, b)| {
                        b.is_ascii_lowercase()
                            || b.is_ascii_digit()
                            || (b == b'-' && i != 0 && i + 1 != part.len())
                    })
            })
    }

    /// Validate prefix bounds, sort lexicographically, and elide redundant nested prefixes.
    pub fn canonicalize_prefixes(prefixes: &[String]) -> Result<Vec<String>> {
        if prefixes.is_empty() || prefixes.len() > crate::control::MAX_PREFILL_PREFIXES {
            return Err(Error::InvalidRequest);
        }
        for prefix in prefixes {
            if prefix.is_empty() || prefix.len() > crate::control::MAX_PREFILL_PREFIX_BYTES {
                return Err(Error::InvalidRequest);
            }
        }
        let mut sorted: Vec<String> = prefixes.to_vec();
        sorted.sort();
        let mut minimal: Vec<String> = Vec::with_capacity(sorted.len());
        for prefix in sorted {
            if minimal
                .last()
                .is_some_and(|prev| prefix.starts_with(prev.as_str()))
            {
                continue;
            }
            minimal.push(prefix);
        }
        Ok(minimal)
    }

    /// Validate published prefills against the catalog's active origin-backed caches.
    pub fn validate_prefills(
        prefills: &[PrefillDefinition],
        definitions: &[CacheDefinition],
    ) -> Result<()> {
        let caches: std::collections::HashMap<&CacheId, &CacheDefinition> =
            definitions.iter().map(|d| (&d.id, d)).collect();
        let mut ids = HashSet::new();
        let mut names = HashSet::new();
        for p in prefills {
            if !crate::control::valid_uuid(&p.id.0)
                || !ids.insert(&p.id)
                || !valid_resource_namespace(&p.namespace)
                || !valid_resource_name(&p.name)
                || !names.insert((&p.namespace, &p.name))
                || p.generation == 0
            {
                return Err(Error::InvalidRequest);
            }
            let Some(cache) = caches.get(&p.cache) else {
                return Err(Error::InvalidRequest);
            };
            if cache.mode.passthrough() || cache.origin.is_none() {
                return Err(Error::InvalidRequest);
            }
            let canonical = canonicalize_prefixes(&p.prefixes)?;
            if canonical != p.prefixes {
                return Err(Error::InvalidRequest);
            }
        }
        Ok(())
    }

    /// Syntax boundaries remain independent of application admission policy.
    #[cfg(test)]
    mod tests {
        use super::*;

        /// Key IDs require their magic and epoch, but leave suffix selection to callers.
        #[test]
        fn key_generation_requires_magic_and_nonzero_epoch_but_not_a_suffix_policy() {
            assert_eq!(KeyId::from_generation(0, 0), Err(Error::InvalidRequest));
            for generation in [1, 256, u64::MAX] {
                for suffix in [0, u32::MAX] {
                    let id = KeyId::from_generation(generation, suffix).unwrap();
                    assert_eq!(id.generation(), Some(generation));
                    let mut invalid = id;
                    invalid.0[0] ^= 1;
                    assert_eq!(invalid.generation(), None);
                    invalid = id;
                    invalid.0[4..12].fill(0);
                    assert_eq!(invalid.generation(), None);
                }
            }
            assert_eq!(KeyId([0; 16]).generation(), None);
        }

        /// UUID spelling rejects aliases while accepting nil and arbitrary versions.
        #[test]
        fn uuid_syntax_rejects_aliases_without_enforcing_version_or_nil_policy() {
            for value in [
                "00000000-0000-0000-0000-000000000000",
                "ffffffff-ffff-ffff-ffff-ffffffffffff",
                "01234567-89ab-cdef-0123-456789abcdef",
            ] {
                assert!(valid_uuid(value));
            }
            for value in [
                "",
                "0123456789abcdef0123456789abcdef",
                "01234567-89AB-cdef-0123-456789abcdef",
                "01234567_89ab-cdef-0123-456789abcdef",
                "01234567-89ab-cdef-0123-456789abcdeg",
                "01234567-89ab-cdef-0123-456789abcde\n",
                "01234567-89ab-cdef-0123-456789abcdé",
            ] {
                assert!(!valid_uuid(value), "{value:?}");
            }
        }
    }
}

/// Validate portable endpoint/site metadata, without imposing a node-ID policy.
/// Reachability is deliberately not part of the wire contract.
pub fn validate_member_metadata(endpoint: &str, site: &str) -> Result<()> {
    let address: std::net::SocketAddr = endpoint.parse().map_err(|_| Error::InvalidRequest)?;
    if address.port() == 0 || endpoint.contains('%') || !valid_site(site) {
        return Err(Error::InvalidRequest);
    }
    Ok(())
}

/// Validate physical NIC identities and normalize their canonical wire order.
/// Rail labels may repeat; physical device/port pairs may not. Device strings
/// retain the wire's UTF-8 acceptance, with no additional local length bound.
pub fn normalize_rails(rails: &mut [RailMapping]) -> Result<()> {
    if rails.len() > 64 {
        return Err(Error::Overloaded);
    }
    let mut physical = std::collections::HashSet::new();
    for nic in rails.iter() {
        if nic.device.is_empty()
            || nic.device.contains(['\0', '\r', '\n'])
            || nic.port == 0
            || !physical.insert((&nic.device, nic.port))
            || nic.numa_node.is_some_and(|n| u32::try_from(n).is_err())
        {
            return Err(Error::InvalidRequest);
        }
    }
    rails.sort_unstable_by(|a, b| (a.rail, &a.device, a.port).cmp(&(b.rail, &b.device, b.port)));
    Ok(())
}

/// Bounded JSON parsing, canonical encoding, and validated wire conversions.
mod codec {
    use super::*;
    use base64::{Engine, engine::general_purpose::STANDARD};
    use serde::{
        Deserialize, Serialize,
        de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor},
    };
    use serde_json::Value;
    use std::collections::HashSet;
    use std::{collections::BTreeMap, fmt, num::NonZeroU32};

    /// Temporary JSON ownership that erases strings on every exit path.
    struct JsonScratch(Value);

    impl Drop for JsonScratch {
        /// Recursively clear secret-bearing JSON before freeing its allocations.
        fn drop(&mut self) {
            /// Wipe strings nested in arrays or object values.
            fn clear(value: &mut Value) {
                use zeroize::Zeroize;
                match value {
                    Value::String(s) => s.zeroize(),
                    Value::Array(values) => values.iter_mut().for_each(clear),
                    Value::Object(values) => values.values_mut().for_each(clear),
                    _ => (),
                }
            }
            clear(&mut self.0);
        }
    }

    /// Current nesting depth for duplicate-rejecting JSON deserialization.
    struct Strict(usize);

    impl<'de> DeserializeSeed<'de> for Strict {
        type Value = Value;

        /// Dispatch JSON values through this depth-bounded visitor.
        fn deserialize<D: serde::Deserializer<'de>>(
            self,
            d: D,
        ) -> std::result::Result<Value, D::Error> {
            d.deserialize_any(self)
        }
    }

    impl<'de> Visitor<'de> for Strict {
        type Value = Value;

        /// Describe the accepted shape without exposing rejected data.
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("bounded JSON")
        }

        /// Preserve a JSON boolean.
        fn visit_bool<E: de::Error>(self, v: bool) -> std::result::Result<Value, E> {
            Ok(Value::Bool(v))
        }

        /// Preserve an unsigned JSON integer.
        fn visit_u64<E: de::Error>(self, v: u64) -> std::result::Result<Value, E> {
            Ok(v.into())
        }

        /// Preserve a signed JSON integer.
        fn visit_i64<E: de::Error>(self, v: i64) -> std::result::Result<Value, E> {
            Ok(v.into())
        }

        /// Reject nonfinite floating-point numbers.
        fn visit_f64<E: de::Error>(self, v: f64) -> std::result::Result<Value, E> {
            serde_json::Number::from_f64(v)
                .map(Value::Number)
                .ok_or_else(|| E::custom("number"))
        }

        /// Copy a borrowed JSON string into the parsed value.
        fn visit_str<E: de::Error>(self, v: &str) -> std::result::Result<Value, E> {
            Ok(Value::String(v.into()))
        }

        /// Take ownership of a decoded JSON string.
        fn visit_string<E: de::Error>(self, v: String) -> std::result::Result<Value, E> {
            Ok(Value::String(v))
        }

        /// Represent JSON null without allocating.
        fn visit_unit<E: de::Error>(self) -> std::result::Result<Value, E> {
            Ok(Value::Null)
        }

        /// Bound array nesting and clear partial values on rejection.
        fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> std::result::Result<Value, A::Error> {
            if self.0 >= 64 {
                return Err(de::Error::custom("depth"));
            }
            let mut scratch = JsonScratch(Value::Array(Vec::new()));
            let v = scratch.0.as_array_mut().unwrap();
            while let Some(x) = a.next_element_seed(Strict(self.0 + 1))? {
                v.push(x);
            }
            Ok(std::mem::take(&mut scratch.0))
        }

        /// Reject duplicate object keys and erase partially decoded values.
        fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> std::result::Result<Value, A::Error> {
            if self.0 >= 64 {
                return Err(de::Error::custom("depth"));
            }
            let mut scratch = JsonScratch(Value::Object(serde_json::Map::new()));
            let v = scratch.0.as_object_mut().unwrap();
            while let Some(k) = a.next_key::<String>()? {
                if v.contains_key(&k) {
                    return Err(de::Error::custom("duplicate"));
                }
                v.insert(k, a.next_value_seed(Strict(self.0 + 1))?);
            }
            Ok(std::mem::take(&mut scratch.0))
        }
    }

    /// Parse one bounded JSON value, rejecting duplicate keys and excessive nesting.
    /// Application-specific DTO decoders also use this shared parsing policy.
    pub fn strict_json(b: &[u8], limit: usize) -> Result<Value> {
        if b.len() > limit {
            return Err(Error::Overloaded);
        }
        let mut d = serde_json::Deserializer::from_slice(b);
        let mut v = JsonScratch(
            Strict(0)
                .deserialize(&mut d)
                .map_err(|_| Error::InvalidRequest)?,
        );
        d.end().map_err(|_| Error::InvalidRequest)?;
        Ok(std::mem::take(&mut v.0))
    }

    /// Decode a typed record after enforcing the shared JSON syntax policy.
    fn decode<T: serde::de::DeserializeOwned>(b: &[u8], limit: usize) -> Result<T> {
        serde_json::from_value(strict_json(b, limit)?).map_err(|_| Error::InvalidRequest)
    }

    /// Encode bounded JSON using the same line-separator escaping as Go.
    fn encode<T: Serialize>(v: &T, limit: usize) -> Result<Vec<u8>> {
        /// Stop serialization before its output exceeds the caller's byte bound.
        struct Bounded {
            bytes: Vec<u8>,

            limit: usize,
        }

        impl std::io::Write for Bounded {
            /// Append only bytes that fit in the remaining output budget.
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                if b.len() > self.limit - self.bytes.len() {
                    return Err(std::io::ErrorKind::FileTooLarge.into());
                }
                self.bytes.extend_from_slice(b);
                Ok(b.len())
            }

            /// Memory-backed output has no pending writes to flush.
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut w = Bounded {
            bytes: Vec::new(),
            limit,
        };
        serde_json::to_writer(&mut w, v).map_err(|_| Error::Overloaded)?;
        // Go's encoder escapes the two JavaScript line separators even with HTML escaping disabled.
        let text = String::from_utf8(w.bytes).map_err(|_| Error::InvalidRequest)?;
        let b = text
            .replace('\u{2028}', "\\u2028")
            .replace('\u{2029}', "\\u2029")
            .into_bytes();
        if b.len() > limit {
            return Err(Error::Overloaded);
        }
        Ok(b)
    }

    /// Require canonical UUID spelling without imposing version policy.
    fn uuid(s: &str) -> Result<()> {
        if valid_uuid(s) {
            Ok(())
        } else {
            Err(Error::InvalidRequest)
        }
    }

    /// Check the schema version before validating the cluster identity.
    fn header(v: u32, c: &str) -> Result<()> {
        if v != SCHEMA_VERSION {
            return Err(Error::IncompatibleMembership);
        }
        uuid(c)
    }

    /// Parse a nonzero decimal cursor with no alternative spellings.
    fn counter(s: &str) -> Result<u64> {
        let n = s.parse::<u64>().map_err(|_| Error::InvalidRequest)?;
        if n == 0 || n.to_string() != s {
            return Err(Error::InvalidRequest);
        }
        Ok(n)
    }

    /// Decode canonical padded base64 for nonsecret wire bytes.
    fn bytes(s: &str) -> Result<Vec<u8>> {
        let b = STANDARD.decode(s).map_err(|_| Error::InvalidRequest)?;
        if STANDARD.encode(&b) != s {
            return Err(Error::InvalidRequest);
        }
        Ok(b)
    }

    /// Require a nonempty list of fully consumed DER certificates.
    fn certificates(v: &[String]) -> Result<Vec<Vec<u8>>> {
        if v.is_empty() {
            return Err(Error::InvalidRequest);
        }
        v.iter()
            .map(|s| {
                let b = bytes(s)?;
                let (rest, _) =
                    x509_parser::parse_x509_certificate(&b).map_err(|_| Error::InvalidRequest)?;
                if !rest.is_empty() {
                    return Err(Error::InvalidRequest);
                }
                Ok(b)
            })
            .collect()
    }

    /// Exact-name enrollment request representation used by serde.
    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Request {
        shares: u32,

        rdma_nics: Vec<Rail>,

        schema_version: u32,

        cluster: String,

        enrollment: String,

        csr_der: String,
    }

    /// Decode enrollment syntax, NIC bounds, and a complete certificate request.
    pub fn decode_enrollment_request(b: &[u8]) -> Result<EnrollmentRequest> {
        let r: Request = decode(b, MAX_ENROLLMENT_BYTES)?;
        if r.shares == 0 {
            return Err(Error::InvalidRequest);
        }
        header(r.schema_version, &r.cluster)?;
        uuid(&r.enrollment)?;
        let csr = bytes(&r.csr_der)?;
        use x509_parser::prelude::FromDer;
        let (rest, _) =
            x509_parser::certification_request::X509CertificationRequest::from_der(&csr)
                .map_err(|_| Error::InvalidRequest)?;
        if !rest.is_empty() {
            return Err(Error::InvalidRequest);
        }
        Ok(EnrollmentRequest {
            shares: r.shares,
            rdma_nics: nics_from_dto(r.rdma_nics)?,
            schema_version: r.schema_version,
            cluster: ClusterId(r.cluster),
            enrollment: EnrollmentId(r.enrollment),
            csr_der: csr,
        })
    }

    /// Encode enrollment only after validating its canonical wire representation.
    pub fn encode_enrollment_request(r: &EnrollmentRequest) -> Result<Vec<u8>> {
        let b = encode(
            &Request {
                shares: r.shares,
                rdma_nics: nics_to_dto(&r.rdma_nics)?,
                schema_version: r.schema_version,
                cluster: r.cluster.0.clone(),
                enrollment: r.enrollment.0.clone(),
                csr_der: STANDARD.encode(&r.csr_der),
            },
            MAX_ENROLLMENT_BYTES,
        )?;
        decode_enrollment_request(&b)?;
        Ok(b)
    }

    /// Exact-name enrollment response with base64 certificate bytes.
    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Response {
        schema_version: u32,

        cluster: String,

        node: String,

        enrollment: String,

        certificate_chain: Vec<String>,
    }

    /// Decode enrollment correlation and certificate syntax without establishing trust.
    pub fn decode_enrollment_response(b: &[u8]) -> Result<EnrollmentResponse> {
        let value = strict_json(b, MAX_ENROLLMENT_BYTES)?;
        // A response saved by an older release can carry fields this schema no
        // longer defines. Classify the schema mismatch before typed decoding so
        // an upgrade re-enrolls instead of failing on an unknown field.
        if value
            .get("schema_version")
            .and_then(Value::as_u64)
            .is_some_and(|version| version != u64::from(SCHEMA_VERSION))
        {
            return Err(Error::IncompatibleMembership);
        }
        let r: Response = serde_json::from_value(value).map_err(|_| Error::InvalidRequest)?;
        header(r.schema_version, &r.cluster)?;
        uuid(&r.node)?;
        uuid(&r.enrollment)?;
        let chain = certificates(&r.certificate_chain)?;
        Ok(EnrollmentResponse {
            schema_version: r.schema_version,
            cluster: ClusterId(r.cluster),
            node: NodeId(r.node),
            enrollment: EnrollmentId(r.enrollment),
            certificate_chain: chain,
        })
    }

    /// Encode an enrollment response and enforce the same validation as decoding.
    pub fn encode_enrollment_response(r: &EnrollmentResponse) -> Result<Vec<u8>> {
        let b = encode(
            &Response {
                schema_version: r.schema_version,
                cluster: r.cluster.0.clone(),
                node: r.node.0.clone(),
                enrollment: r.enrollment.0.clone(),
                certificate_chain: r
                    .certificate_chain
                    .iter()
                    .map(|c| STANDARD.encode(c))
                    .collect(),
            },
            MAX_ENROLLMENT_BYTES,
        )?;
        decode_enrollment_response(&b)?;
        Ok(b)
    }

    /// Physical NIC wire record with absent-but-not-null optional fields.
    #[derive(Clone, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Rail {
        device: String,

        port: u8,

        rail: u16,

        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "nonnull_gid"
        )]
        gid: Option<String>,

        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "nonnull_optional"
        )]
        numa_node: Option<u32>,
    }

    /// Accept a present NUMA node only when it is an unsigned integer.
    fn nonnull_optional<'de, D: serde::Deserializer<'de>>(
        d: D,
    ) -> std::result::Result<Option<u32>, D::Error> {
        u32::deserialize(d).map(Some)
    }

    /// Accept a present GID only when it is a string, never explicit null.
    fn nonnull_gid<'de, D: serde::Deserializer<'de>>(
        d: D,
    ) -> std::result::Result<Option<String>, D::Error> {
        String::deserialize(d).map(Some)
    }

    /// Validate physical NIC identities and sort their logical rail mappings.
    fn nics_from_dto(nics: Vec<Rail>) -> Result<Vec<RailMapping>> {
        if nics.len() > 64 {
            return Err(Error::Overloaded);
        }
        let mut result = Vec::new();
        for nic in nics {
            let gid = nic
                .gid
                .map(|value| {
                    crate::codec::decode_hex(value.as_bytes()).map_err(|_| Error::InvalidRequest)
                })
                .transpose()?;
            result.push(RailMapping {
                device: nic.device,
                port: nic.port,
                rail: RailId(nic.rail),
                gid,
                numa_node: nic.numa_node.map(|n| n as usize),
            });
        }
        normalize_rails(&mut result)?;
        Ok(result)
    }

    /// Encode optional NIC fields and sort without mutating caller-owned mappings.
    fn nics_to_dto(nics: &[RailMapping]) -> Result<Vec<Rail>> {
        let mut result = nics
            .iter()
            .map(|nic| {
                Ok(Rail {
                    device: nic.device.clone(),
                    port: nic.port,
                    rail: nic.rail.0,
                    gid: nic.gid.map(|gid| crate::codec::encode_hex(&gid)),
                    numa_node: nic
                        .numa_node
                        .map(u32::try_from)
                        .transpose()
                        .map_err(|_| Error::InvalidRequest)?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        result.sort_by(|a, b| (a.rail, &a.device, a.port).cmp(&(b.rail, &b.device, b.port)));
        Ok(result)
    }

    /// Membership JSON record before syntax validation and normalization.
    #[derive(Clone, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct MemberDto {
        node: String,

        shares: u32,

        peer_endpoint: String,

        rdma_nics: Vec<Rail>,

        site: String,
    }

    /// Cache JSON record before canonical socket validation.
    #[derive(Clone, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Cache {
        id: String,

        name: String,

        client_socket: String,

        origin_socket: String,

        // Required: field order must match Go's canonical content.
        priority: u16,

        // Optional and omitted for cached caches, so their canonical bytes are unchanged.
        #[serde(default, skip_serializing_if = "ModeDto::is_cached")]
        mode: ModeDto,

        // Optional and omitted when absent, so caches without an origin keep
        // their canonical bytes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<OriginDto>,
    }

    /// Wire spelling of `OriginDefinition`.
    #[derive(Clone, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct OriginDto {
        azure: AzureDto,

        #[serde(rename = "metadataTTLMillis")]
        metadata_ttl_millis: u64,

        #[serde(rename = "requestTimeoutMillis")]
        request_timeout_millis: u64,

        #[serde(rename = "maxConcurrentRequests")]
        max_concurrent_requests: u32,

        // Optional and omitted when false, so caches that do not opt in keep
        // their canonical bytes and older parsers still accept them.
        #[serde(
            rename = "metadataImmutable",
            default,
            skip_serializing_if = "std::ops::Not::not"
        )]
        metadata_immutable: bool,
    }

    /// Wire spelling of `AzureOriginDefinition`.
    #[derive(Clone, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct AzureDto {
        #[serde(rename = "containerURL")]
        container_url: String,

        credential: CredentialDto,
    }

    /// Wire spelling of `AzureCredential`: an object with exactly one key.
    #[derive(Clone, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    enum CredentialDto {
        Anonymous {},

        ManagedIdentity {
            #[serde(rename = "clientID", default, skip_serializing_if = "Option::is_none")]
            client_id: Option<String>,
        },

        WorkloadIdentity {
            #[serde(rename = "clientID")]
            client_id: String,

            #[serde(rename = "tenantID")]
            tenant_id: String,
        },
    }

    impl OriginDto {
        fn from_definition(o: &crate::control::OriginDefinition) -> Result<Self> {
            let millis =
                |d: Duration| u64::try_from(d.as_millis()).map_err(|_| Error::InvalidRequest);
            Ok(Self {
                azure: AzureDto {
                    container_url: o.azure.container_url.as_str().into(),
                    credential: match &o.azure.credential {
                        crate::control::AzureCredential::Anonymous => CredentialDto::Anonymous {},
                        crate::control::AzureCredential::ManagedIdentity { client_id } => {
                            CredentialDto::ManagedIdentity {
                                client_id: client_id.clone(),
                            }
                        }
                        crate::control::AzureCredential::WorkloadIdentity {
                            client_id,
                            tenant_id,
                        } => CredentialDto::WorkloadIdentity {
                            client_id: client_id.clone(),
                            tenant_id: tenant_id.clone(),
                        },
                    },
                },
                metadata_ttl_millis: millis(o.metadata_ttl)?,
                request_timeout_millis: millis(o.request_timeout)?,
                max_concurrent_requests: o.max_concurrent_requests,
                metadata_immutable: o.metadata_immutable,
            })
        }

        fn into_definition(self) -> Result<crate::control::OriginDefinition> {
            Ok(crate::control::OriginDefinition {
                azure: crate::control::AzureOriginDefinition {
                    container_url: crate::control::AzureContainerUrl::parse(
                        &self.azure.container_url,
                    )?,
                    credential: match self.azure.credential {
                        CredentialDto::Anonymous {} => crate::control::AzureCredential::Anonymous,
                        CredentialDto::ManagedIdentity { client_id } => {
                            crate::control::AzureCredential::ManagedIdentity { client_id }
                        }
                        CredentialDto::WorkloadIdentity {
                            client_id,
                            tenant_id,
                        } => crate::control::AzureCredential::WorkloadIdentity {
                            client_id,
                            tenant_id,
                        },
                    },
                },
                metadata_ttl: Duration::from_millis(self.metadata_ttl_millis),
                request_timeout: Duration::from_millis(self.request_timeout_millis),
                max_concurrent_requests: self.max_concurrent_requests,
                metadata_immutable: self.metadata_immutable,
            })
        }
    }

    /// Wire spelling of `CacheMode`. `Cached` is never written or accepted: a
    /// cached cache omits the field, which keeps one canonical encoding.
    #[derive(Clone, Copy, Default, Eq, PartialEq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    enum ModeDto {
        #[default]
        #[serde(skip)]
        Cached,

        PassthroughPeers,

        PassthroughLocal,
    }

    impl ModeDto {
        fn is_cached(&self) -> bool {
            *self == Self::Cached
        }
    }

    impl From<ModeDto> for CacheMode {
        fn from(mode: ModeDto) -> Self {
            match mode {
                ModeDto::Cached => Self::Cached,
                ModeDto::PassthroughPeers => Self::PassthroughPeers,
                ModeDto::PassthroughLocal => Self::PassthroughLocal,
            }
        }
    }

    impl From<CacheMode> for ModeDto {
        fn from(mode: CacheMode) -> Self {
            match mode {
                CacheMode::Cached => Self::Cached,
                CacheMode::PassthroughPeers => Self::PassthroughPeers,
                CacheMode::PassthroughLocal => Self::PassthroughLocal,
            }
        }
    }

    /// Full publication with decimal-string cursors for cross-language precision.
    #[derive(Clone, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct PublicationDto {
        schema_version: u32,

        cluster: String,

        sequence: String,

        membership_version: String,

        members: Vec<MemberDto>,

        caches: Vec<Cache>,

        pools: Vec<PoolDto>,

        #[serde(
            default,
            skip_serializing_if = "Vec::is_empty",
            deserialize_with = "nonnull_prefills"
        )]
        prefills: Vec<PrefillDto>,
    }

    /// Published CachePrefill JSON record.
    #[derive(Clone, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct PrefillDto {
        id: String,

        namespace: String,

        name: String,

        generation: String,

        cache: String,

        prefixes: Vec<String>,
    }

    /// Accept present prefills only as an array, never explicit null.
    fn nonnull_prefills<'de, D: serde::Deserializer<'de>>(
        d: D,
    ) -> std::result::Result<Vec<PrefillDto>, D::Error> {
        Vec::<PrefillDto>::deserialize(d)
    }

    /// Convert decoded prefills; validation happens against the decoded catalog.
    fn prefills_from_dto(prefills: Vec<PrefillDto>) -> Result<Vec<PrefillDefinition>> {
        let mut out = Vec::with_capacity(prefills.len());
        for p in prefills {
            out.push(PrefillDefinition {
                id: PrefillId(p.id),
                namespace: p.namespace,
                name: p.name,
                generation: counter(&p.generation)?,
                cache: CacheId(p.cache),
                prefixes: p.prefixes,
            });
        }
        out.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(out)
    }

    /// Encode prefills in canonical order: by ID, with sorted minimal prefixes.
    fn prefills_to_dto(prefills: &[PrefillDefinition]) -> Result<Vec<PrefillDto>> {
        let mut out = Vec::with_capacity(prefills.len());
        for p in prefills {
            if p.generation == 0 {
                return Err(Error::InvalidRequest);
            }
            out.push(PrefillDto {
                id: p.id.0.clone(),
                namespace: p.namespace.clone(),
                name: p.name.clone(),
                generation: p.generation.to_string(),
                cache: p.cache.0.clone(),
                prefixes: canonicalize_prefixes(&p.prefixes)?,
            });
        }
        out.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(out)
    }

    /// Pool JSON record. `members` is absent, never null, for the default pool.
    #[derive(Clone, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct PoolDto {
        id: String,

        rank: u64,

        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "nonnull_indexes"
        )]
        members: Option<Vec<u32>>,

        caches: Vec<String>,
    }

    /// Accept present pool members only as an array, never explicit null.
    fn nonnull_indexes<'de, D: serde::Deserializer<'de>>(
        d: D,
    ) -> std::result::Result<Option<Vec<u32>>, D::Error> {
        Vec::<u32>::deserialize(d).map(Some)
    }

    /// Convert decoded pools; validation happens against the decoded catalog.
    fn pools_from_dto(pools: Vec<PoolDto>) -> Vec<Pool> {
        let mut pools: Vec<_> = pools
            .into_iter()
            .map(|p| Pool {
                id: PoolId(p.id),
                rank: p.rank,
                members: p.members,
                caches: p.caches.into_iter().map(CacheId).collect(),
            })
            .collect();
        pools.sort_by(|a, b| a.id.cmp(&b.id));
        pools
    }

    /// Encode pools in canonical order: by ID, with sorted cache IDs.
    fn pools_to_dto(pools: &[Pool]) -> Vec<PoolDto> {
        let mut out: Vec<_> = pools
            .iter()
            .map(|p| {
                let mut caches: Vec<String> = p.caches.iter().map(|c| c.0.clone()).collect();
                caches.sort();
                PoolDto {
                    id: p.id.0.clone(),
                    rank: p.rank,
                    members: p.members.clone(),
                    caches,
                }
            })
            .collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    /// Decode and normalize a bounded full publication.
    pub fn decode_publication(b: &[u8]) -> Result<Publication> {
        publication_from_value(strict_json(b, MAX_PUBLICATION_BYTES)?)
    }

    /// Validate a full publication from already-parsed strict JSON.
    fn publication_from_value(value: Value) -> Result<Publication> {
        if value
            .get("members")
            .and_then(Value::as_array)
            .is_some_and(|a| a.len() > MAX_MEMBERS)
        {
            return Err(Error::Overloaded);
        }
        let p: PublicationDto = serde_json::from_value(value).map_err(|_| Error::InvalidRequest)?;
        publication_from_dto(p)
    }

    /// Validate both decoded wire publications and direct in-process candidates.
    fn publication_from_dto(p: PublicationDto) -> Result<Publication> {
        header(p.schema_version, &p.cluster)?;
        let sequence = PublicationSequence(counter(&p.sequence)?);
        let membership_version = MembershipVersion(counter(&p.membership_version)?);
        if p.members.len() > MAX_MEMBERS {
            return Err(Error::Overloaded);
        }
        let mut nodes = HashSet::new();
        let mut members = Vec::with_capacity(p.members.len());
        for m in p.members {
            uuid(&m.node)?;
            if !nodes.insert(m.node.clone()) {
                return Err(Error::InvalidRequest);
            }
            validate_member_metadata(&m.peer_endpoint, &m.site)?;
            let rails = nics_from_dto(m.rdma_nics)?;
            members.push(Member {
                node: NodeId(m.node),
                shares: NonZeroU32::new(m.shares).ok_or(Error::InvalidRequest)?,
                peer_endpoint: m.peer_endpoint,
                rails,
                site: m.site,
            });
        }
        members.sort_by(|a, b| a.node.cmp(&b.node));
        let mut caches = p
            .caches
            .into_iter()
            .map(|c| {
                Ok(CacheDefinition {
                    id: CacheId(c.id),
                    name: c.name,
                    client_socket: c.client_socket.into(),
                    origin_socket: c.origin_socket.into(),
                    priority: c.priority,
                    mode: c.mode.into(),
                    origin: c.origin.map(OriginDto::into_definition).transpose()?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        validate_definitions(&caches)?;
        caches.sort_by(|a, b| a.id.cmp(&b.id));
        let mut pools = pools_from_dto(p.pools);
        validate_pools(&pools, members.len(), &caches)?;
        for pool in &mut pools {
            pool.caches.sort();
        }
        let prefills = prefills_from_dto(p.prefills)?;
        validate_prefills(&prefills, &caches)?;
        Ok(Publication {
            schema_version: p.schema_version,
            cluster: ClusterId(p.cluster),
            sequence,
            membership_version,
            members,
            caches,
            pools,
            prefills,
        })
    }

    /// Build sorted JSON records without changing the caller's publication.
    fn dto(p: &Publication) -> Result<PublicationDto> {
        let mut members = Vec::new();
        for m in &p.members {
            let rdma_nics = nics_to_dto(&m.rails)?;
            members.push(MemberDto {
                node: m.node.0.clone(),
                shares: m.shares.get(),
                peer_endpoint: m.peer_endpoint.clone(),
                rdma_nics,
                site: m.site.clone(),
            });
        }
        members.sort_by(|a, b| a.node.cmp(&b.node));
        let mut caches = Vec::new();
        for c in &p.caches {
            caches.push(Cache {
                id: c.id.0.clone(),
                name: c.name.clone(),
                client_socket: c
                    .client_socket
                    .to_str()
                    .ok_or(Error::InvalidRequest)?
                    .into(),
                origin_socket: c
                    .origin_socket
                    .to_str()
                    .ok_or(Error::InvalidRequest)?
                    .into(),
                priority: c.priority,
                mode: c.mode.into(),
                origin: c
                    .origin
                    .as_ref()
                    .map(OriginDto::from_definition)
                    .transpose()?,
            });
        }
        caches.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(PublicationDto {
            schema_version: p.schema_version,
            cluster: p.cluster.0.clone(),
            sequence: p.sequence.0.to_string(),
            membership_version: p.membership_version.0.to_string(),
            members,
            caches,
            pools: pools_to_dto(&p.pools),
            prefills: prefills_to_dto(&p.prefills)?,
        })
    }

    /// Encode a full publication only when its records and byte size are valid.
    pub fn encode_publication(p: &Publication) -> Result<Vec<u8>> {
        if p.members.len() > MAX_MEMBERS {
            return Err(Error::Overloaded);
        }
        let d = dto(p)?;
        let b = encode(&d, MAX_PUBLICATION_BYTES)?;
        publication_from_dto(d)?;
        Ok(b)
    }

    /// Validate and normalize a local publication without decoding JSON again.
    pub fn validate_publication(p: &Publication) -> Result<Publication> {
        if p.members.len() > MAX_MEMBERS {
            return Err(Error::Overloaded);
        }
        let d = dto(p)?;
        // Preserve the wire byte bound even for callers that bypass decoding.
        encode(&d, MAX_PUBLICATION_BYTES)?;
        publication_from_dto(d)
    }

    /// Produce stable content and membership bytes independent of cursor values.
    pub fn canonical_content(p: &Publication) -> Result<(Vec<u8>, Vec<u8>)> {
        let mut d = dto(p)?;
        d.sequence = "1".into();
        d.membership_version = "1".into();
        encode(&d, MAX_PUBLICATION_BYTES)?;
        publication_from_dto(d.clone())?;
        /// Canonical publication content without changing cursors.
        #[derive(Serialize)]
        struct Content<'a> {
            schema_version: u32,

            cluster: &'a str,

            members: &'a [MemberDto],

            caches: &'a [Cache],

            pools: &'a [PoolDto],

            #[serde(skip_serializing_if = "<[PrefillDto]>::is_empty")]
            prefills: &'a [PrefillDto],
        }

        /// Canonical membership bytes exclude cursors and cache definitions, but
        /// include pools, so pool or cache-to-pool changes take a new version.
        #[derive(Serialize)]
        struct Membership<'a> {
            schema_version: u32,

            cluster: &'a str,

            members: &'a [MemberDto],

            pools: &'a [PoolDto],
        }
        Ok((
            encode(
                &Content {
                    schema_version: d.schema_version,
                    cluster: &d.cluster,
                    members: &d.members,
                    caches: &d.caches,
                    pools: &d.pools,
                    prefills: &d.prefills,
                },
                MAX_PUBLICATION_BYTES,
            )?,
            encode(
                &Membership {
                    schema_version: d.schema_version,
                    cluster: &d.cluster,
                    members: &d.members,
                    pools: &d.pools,
                },
                MAX_PUBLICATION_BYTES,
            )?,
        ))
    }

    /// Incremental publication bound to exact base and target content hashes.
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct DeltaDto {
        delta_version: u32,

        cluster: String,

        base_sequence: String,

        base_hash: String,

        sequence: String,

        membership_version: String,

        content_hash: String,

        upsert_members: Vec<MemberDto>,

        remove_members: Vec<String>,

        caches: Vec<Cache>,

        /// Complete pool list of the target; member indexes refer to its members.
        pools: Vec<PoolDto>,

        #[serde(
            default,
            skip_serializing_if = "Vec::is_empty",
            deserialize_with = "nonnull_prefills"
        )]
        prefills: Vec<PrefillDto>,
    }

    /// Hash the canonical publication content using lowercase SHA-256 hexadecimal.
    pub fn content_hash(p: &Publication) -> Result<String> {
        use sha2::Digest;
        let (content, _) = canonical_content(p)?;
        Ok(format!("{:x}", sha2::Sha256::digest(content)))
    }

    /// Apply only against the exact authenticated base. Caller requests a full image
    /// on any delta failure; no partially applied state is ever published.
    pub fn apply_delta(base: &Publication, bytes: &[u8]) -> Result<Publication> {
        let value = strict_json(bytes, MAX_DELTA_BYTES)?;
        apply_delta_value(base, &content_hash(base)?, value).map(|(next, _)| next)
    }

    /// Byte bound for one encoded delta.
    const MAX_DELTA_BYTES: usize = 4 * 1024 * 1024;

    /// Decode a publication response once, as a delta when it carries a
    /// top-level `delta_version` and `base` is supplied, and otherwise as a
    /// full image. Returns the validated publication and its [`content_hash`].
    ///
    /// `base` pairs the retained base with its [`content_hash`], which the
    /// caller must have computed from that exact publication; it saves
    /// rehashing the base on every delta. Full images and deltas cannot be
    /// confused: both schemas reject unknown fields, and only deltas carry
    /// `delta_version`. A delta is still bound to the base and target content
    /// hashes exactly as in [`apply_delta`].
    pub fn decode_publication_response(
        bytes: &[u8],
        base: Option<(&Publication, &str)>,
    ) -> Result<(Publication, String)> {
        let value = strict_json(bytes, MAX_PUBLICATION_BYTES)?;
        let delta = value
            .as_object()
            .is_some_and(|object| object.contains_key("delta_version"));
        match base {
            Some((base, base_hash)) if delta => {
                if bytes.len() > MAX_DELTA_BYTES {
                    return Err(Error::Overloaded);
                }
                apply_delta_value(base, base_hash, value)
            }
            _ => {
                let next = publication_from_value(value)?;
                let hash = content_hash(&next)?;
                Ok((next, hash))
            }
        }
    }

    /// Apply a parsed delta against `base`, whose content hash is `base_hash`,
    /// and return the target with its verified content hash.
    fn apply_delta_value(
        base: &Publication,
        base_hash: &str,
        value: Value,
    ) -> Result<(Publication, String)> {
        debug_assert_eq!(content_hash(base).ok().as_deref(), Some(base_hash));
        let d: DeltaDto = serde_json::from_value(value).map_err(|_| Error::InvalidRequest)?;
        if d.delta_version != DELTA_VERSION
            || d.cluster != base.cluster.0
            || counter(&d.base_sequence)? != base.sequence.0
            || d.base_hash != base_hash
            || counter(&d.sequence)? <= base.sequence.0
            || counter(&d.membership_version)? < base.membership_version.0
        {
            return Err(Error::Replay);
        }
        let mut original = dto(base)?;
        let mut members: BTreeMap<_, _> = original
            .members
            .into_iter()
            .map(|m| (m.node.clone(), m))
            .collect();
        let mut seen = HashSet::new();
        for id in d.remove_members {
            if !seen.insert(id.clone()) || members.remove(&id).is_none() {
                return Err(Error::InvalidRequest);
            }
        }
        for member in d.upsert_members {
            if !seen.insert(member.node.clone()) {
                return Err(Error::InvalidRequest);
            }
            members.insert(member.node.clone(), member);
        }
        if members.len() > MAX_MEMBERS {
            return Err(Error::Overloaded);
        }
        original.members = members.into_values().collect();
        original.caches = d.caches;
        original.pools = d.pools;
        original.prefills = d.prefills;
        original.sequence = d.sequence;
        original.membership_version = d.membership_version;
        encode(&original, MAX_PUBLICATION_BYTES)?;
        let next = publication_from_dto(original)?;
        let hash = content_hash(&next)?;
        if hash != d.content_hash {
            return Err(Error::Replay);
        }
        Ok((next, hash))
    }

    /// Complete wire keyring with encoded certificates and one compact,
    /// zeroizing key table (see [`encode_cache_keys`]).
    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Bundle {
        schema_version: u32,

        cluster: String,

        generation: String,

        peer_trust_roots: Vec<String>,

        cache_keys: EncodedKeyMaterial,
    }

    /// Own encoded secrets immediately, including during partial DTO construction.
    struct EncodedKeyMaterial(zeroize::Zeroizing<String>);

    impl Serialize for EncodedKeyMaterial {
        /// Preserve the base64 string representation.
        fn serialize<S: serde::Serializer>(
            &self,
            serializer: S,
        ) -> std::result::Result<S::Ok, S::Error> {
            serializer.serialize_str(&self.0)
        }
    }

    impl<'de> Deserialize<'de> for EncodedKeyMaterial {
        /// Immediately wrap decoded string ownership so later field errors wipe it.
        fn deserialize<D: serde::Deserializer<'de>>(
            deserializer: D,
        ) -> std::result::Result<Self, D::Error> {
            String::deserialize(deserializer).map(|value| Self(zeroize::Zeroizing::new(value)))
        }
    }

    /// Parse a canonical lowercase UUID into its 16 bytes.
    pub fn uuid_bytes(value: &str) -> Option<[u8; 16]> {
        if !valid_uuid(value) {
            return None;
        }
        let mut out = [0u8; 16];
        let mut digits = value.bytes().filter(|b| *b != b'-');
        for byte in &mut out {
            let hi = (digits.next()? as char).to_digit(16)?;
            let lo = (digits.next()? as char).to_digit(16)?;
            *byte = (hi * 16 + lo) as u8;
        }
        Some(out)
    }

    /// Render 16 bytes as a canonical lowercase UUID.
    pub fn uuid_string(bytes: &[u8; 16]) -> String {
        let mut s = String::with_capacity(36);
        for (i, b) in bytes.iter().enumerate() {
            if matches!(i, 4 | 6 | 8 | 10) {
                s.push('-');
            }
            s.push_str(&format!("{b:02x}"));
        }
        s
    }

    const STATE_PREPARED: u8 = 0;
    const STATE_ACTIVE: u8 = 1;
    const STATE_DECRYPT: u8 = 2;
    const STATE_MASK: u8 = 0b11;
    const PURPOSE_ORIGIN: u8 = 0b100;

    fn flags(key: &CacheEncryptionKey) -> u8 {
        let state = match key.state {
            CacheKeyState::Prepared => STATE_PREPARED,
            CacheKeyState::Active => STATE_ACTIVE,
            CacheKeyState::Decrypt => STATE_DECRYPT,
        };
        match key.key.purpose {
            CacheKeyPurpose::Page => state,
            CacheKeyPurpose::OriginCredentials => state | PURPOSE_ORIGIN,
        }
    }

    fn purpose_rank(p: CacheKeyPurpose) -> u8 {
        match p {
            CacheKeyPurpose::Page => 0,
            CacheKeyPurpose::OriginCredentials => 1,
        }
    }

    /// Check the per-cache key rules shared by the wire bundle and the
    /// authority's durable record:
    /// - every cache ID is a canonical UUID and every key ID is unique per cache;
    /// - every key was created at or before `generation`;
    /// - each cache and purpose has exactly one active key and at most one
    ///   prepared key;
    /// - origin credential keys have no decrypt keys, and page keys have at
    ///   most [`MAX_RETAINED_PAGE_KEYS`]` - 1` decrypt keys.
    ///
    /// Runs in `O(n log n)`.
    pub fn validate_cache_keys(keys: &[CacheEncryptionKey], generation: u64) -> Result<()> {
        if keys.len() > MAX_BUNDLE_KEYS {
            return Err(Error::InvalidRequest);
        }
        let mut ids = HashSet::with_capacity(keys.len());
        let mut groups: BTreeMap<(&str, u8), [usize; 3]> = BTreeMap::new();
        for k in keys {
            uuid(&k.key.cache.0)?;
            let created = k.key.id.generation().ok_or(Error::InvalidRequest)?;
            if created > generation
                || !ids.insert((
                    k.key.cache.0.as_str(),
                    purpose_rank(k.key.purpose),
                    k.key.id.0,
                ))
            {
                return Err(Error::InvalidRequest);
            }
            let counts = groups
                .entry((k.key.cache.0.as_str(), purpose_rank(k.key.purpose)))
                .or_default();
            counts[(flags(k) & STATE_MASK) as usize] += 1;
        }
        for ((_, purpose), [prepared, active, decrypt]) in groups {
            let max_decrypt = if purpose == 0 {
                MAX_RETAINED_PAGE_KEYS - 1
            } else {
                0
            };
            if active != 1 || prepared > 1 || decrypt > max_decrypt {
                return Err(Error::InvalidRequest);
            }
        }
        Ok(())
    }

    /// Encode keys as the compact binary key table: per cache, in ascending
    /// cache UUID order, a group of `cache uuid (16) | key count (1)` followed
    /// by `id (16) | material (32) | flags (1)` per key in ascending
    /// `(purpose, id)` order. Flags bits 0-1 are the state (0 prepared,
    /// 1 active, 2 decrypt) and bit 2 is set for origin credential keys.
    ///
    /// The output holds secrets and is wiped on drop.
    pub fn encode_cache_keys(keys: &[CacheEncryptionKey]) -> Result<zeroize::Zeroizing<Vec<u8>>> {
        let mut order: Vec<([u8; 16], u8, [u8; 16], &CacheEncryptionKey)> =
            Vec::with_capacity(keys.len());
        for k in keys {
            let cache = uuid_bytes(&k.key.cache.0).ok_or(Error::InvalidRequest)?;
            order.push((cache, purpose_rank(k.key.purpose), k.key.id.0, k));
        }
        order.sort_unstable_by_key(|a| (a.0, a.1, a.2));
        let groups = order
            .chunk_by(|a, b| a.0 == b.0)
            .map(|g| g.len())
            .collect::<Vec<_>>();
        let mut out = zeroize::Zeroizing::new(Vec::with_capacity(
            groups.len() * KEY_GROUP_HEADER_BYTES + keys.len() * KEY_RECORD_BYTES,
        ));
        let mut at = 0;
        for len in groups {
            let group = &order[at..at + len];
            at += len;
            if len > MAX_KEYS_PER_CACHE {
                return Err(Error::InvalidRequest);
            }
            out.extend_from_slice(&group[0].0);
            out.push(len as u8);
            for (_, _, id, k) in group {
                out.extend_from_slice(id);
                out.extend_from_slice(&k.material);
                out.push(flags(k));
            }
        }
        Ok(out)
    }

    /// Decode and validate a key table written by [`encode_cache_keys`].
    /// Only the canonical encoding is accepted.
    pub fn decode_cache_keys(raw: &[u8], generation: u64) -> Result<Vec<CacheEncryptionKey>> {
        let mut keys = Vec::new();
        let mut rest = raw;
        let mut last_cache: Option<[u8; 16]> = None;
        while !rest.is_empty() {
            if rest.len() < KEY_GROUP_HEADER_BYTES {
                return Err(Error::InvalidRequest);
            }
            let cache: [u8; 16] = rest[..16].try_into().map_err(|_| Error::InvalidRequest)?;
            let count = rest[16] as usize;
            rest = &rest[KEY_GROUP_HEADER_BYTES..];
            if count == 0
                || count > MAX_KEYS_PER_CACHE
                || last_cache.is_some_and(|l| l >= cache)
                || rest.len() < count * KEY_RECORD_BYTES
            {
                return Err(Error::InvalidRequest);
            }
            last_cache = Some(cache);
            let cache_id = uuid_string(&cache);
            let mut last: Option<(u8, [u8; 16])> = None;
            for record in rest[..count * KEY_RECORD_BYTES].chunks_exact(KEY_RECORD_BYTES) {
                let id: [u8; 16] = record[..16].try_into().map_err(|_| Error::InvalidRequest)?;
                let flag = record[48];
                let state = match flag & STATE_MASK {
                    STATE_PREPARED => CacheKeyState::Prepared,
                    STATE_ACTIVE => CacheKeyState::Active,
                    STATE_DECRYPT => CacheKeyState::Decrypt,
                    _ => return Err(Error::InvalidRequest),
                };
                if flag & !(STATE_MASK | PURPOSE_ORIGIN) != 0 {
                    return Err(Error::InvalidRequest);
                }
                let purpose = if flag & PURPOSE_ORIGIN != 0 {
                    CacheKeyPurpose::OriginCredentials
                } else {
                    CacheKeyPurpose::Page
                };
                let order = (purpose_rank(purpose), id);
                if last.is_some_and(|l| l >= order) {
                    return Err(Error::InvalidRequest);
                }
                last = Some(order);
                let mut material = zeroize::Zeroizing::new([0u8; 32]);
                material.copy_from_slice(&record[16..48]);
                keys.push(CacheEncryptionKey::new(
                    CacheKeyRef {
                        cache: CacheId(cache_id.clone()),
                        id: KeyId(id),
                        purpose,
                    },
                    state,
                    material,
                ));
            }
            rest = &rest[count * KEY_RECORD_BYTES..];
        }
        validate_cache_keys(&keys, generation)?;
        Ok(keys)
    }

    /// Encode a key table as canonical padded base64 in zeroizing storage.
    pub fn encode_cache_keys_base64(
        keys: &[CacheEncryptionKey],
    ) -> Result<zeroize::Zeroizing<String>> {
        let raw = encode_cache_keys(keys)?;
        let mut out = zeroize::Zeroizing::new(String::with_capacity(raw.len().div_ceil(3) * 4));
        STANDARD.encode_string(&*raw, &mut out);
        Ok(out)
    }

    /// Decode a base64 key table from [`encode_cache_keys_base64`].
    pub fn decode_cache_keys_base64(
        encoded: &str,
        generation: u64,
    ) -> Result<Vec<CacheEncryptionKey>> {
        if encoded.len() > MAX_BUNDLE_BYTES {
            return Err(Error::InvalidRequest);
        }
        let mut raw = zeroize::Zeroizing::new(Vec::with_capacity(encoded.len() / 4 * 3));
        STANDARD
            .decode_vec(encoded, &mut raw)
            .map_err(|_| Error::InvalidRequest)?;
        let mut canonical = zeroize::Zeroizing::new(String::with_capacity(encoded.len()));
        STANDARD.encode_string(&*raw, &mut canonical);
        if canonical.as_str() != encoded {
            return Err(Error::InvalidRequest);
        }
        decode_cache_keys(&raw, generation)
    }

    /// Decode a bounded bundle with canonical keys and exactly one active key per group.
    pub fn decode_bundle(b: &[u8]) -> Result<KeyringBundle> {
        let scratch = JsonScratch(strict_json(b, MAX_BUNDLE_BYTES)?);
        let r = Bundle::deserialize(&scratch.0).map_err(|_| Error::InvalidRequest)?;
        if r.schema_version != KEYRING_SCHEMA_VERSION {
            return Err(Error::IncompatibleMembership);
        }
        uuid(&r.cluster)?;
        let generation = BundleGeneration(counter(&r.generation)?);
        let roots = certificates(&r.peer_trust_roots)?;
        if roots.iter().collect::<HashSet<_>>().len() != roots.len() {
            return Err(Error::InvalidRequest);
        }
        let keys = decode_cache_keys_base64(&r.cache_keys.0, generation.0)?;
        Ok(KeyringBundle {
            schema_version: r.schema_version,
            cluster: ClusterId(r.cluster),
            generation,
            peer_trust_roots: roots,
            cache_keys: keys,
        })
    }

    /// Encode and validate a keyring; returned bytes contain caller-owned secrets.
    pub fn encode_bundle(b: &KeyringBundle) -> Result<Vec<u8>> {
        let raw = Bundle {
            schema_version: b.schema_version,
            cluster: b.cluster.0.clone(),
            generation: b.generation.0.to_string(),
            peer_trust_roots: b
                .peer_trust_roots
                .iter()
                .map(|r| STANDARD.encode(r))
                .collect(),
            cache_keys: EncodedKeyMaterial(encode_cache_keys_base64(&b.cache_keys)?),
        };
        /// Bounded secret output that is erased unless successfully transferred.
        struct BundleOutput(zeroize::Zeroizing<Vec<u8>>);

        impl std::io::Write for BundleOutput {
            /// Refuse bytes beyond the fixed bundle capacity before copying secrets.
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                if bytes.len() > MAX_BUNDLE_BYTES - self.0.len() {
                    return Err(std::io::ErrorKind::FileTooLarge.into());
                }
                self.0.extend_from_slice(bytes);
                Ok(bytes.len())
            }

            /// In-memory serialization has no pending external writes.
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        // Fixed maximum capacity prevents reallocating and freeing a partially
        // serialized secret. All bundle fields are ASCII after validation.
        let mut encoded = BundleOutput(zeroize::Zeroizing::new(Vec::with_capacity(
            MAX_BUNDLE_BYTES,
        )));
        serde_json::to_writer(&mut encoded, &raw).map_err(|_| Error::Overloaded)?;
        decode_bundle(&encoded.0)?;
        Ok(std::mem::take(&mut *encoded.0))
    }

    /// Decode a known control error code without retaining the input payload.
    pub fn decode_error(b: &[u8]) -> Result<ErrorResponse> {
        /// Exact-name error DTO rejecting any extra response fields.
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Failure {
            code: String,
        }
        let f: Failure = decode(b, MAX_ENROLLMENT_BYTES)?;
        let code = match f.code.as_str() {
            "invalid_request" => ProtocolFailure::InvalidRequest,
            "unauthenticated" => ProtocolFailure::Unauthenticated,
            "forbidden" => ProtocolFailure::Forbidden,
            "conflict" => ProtocolFailure::Conflict,
            "too_large" => ProtocolFailure::TooLarge,
            "unsupported_version" => ProtocolFailure::UnsupportedVersion,
            "overloaded" => ProtocolFailure::Overloaded,
            "unavailable" => ProtocolFailure::Unavailable,
            _ => return Err(Error::InvalidRequest),
        };
        Ok(ErrorResponse { code })
    }

    /// Encode the stable snake-case spelling of a control failure.
    pub fn encode_error(response: &ErrorResponse) -> Result<Vec<u8>> {
        /// Borrow the static wire spelling without allocating another string.
        #[derive(Serialize)]
        struct Failure<'a> {
            code: &'a str,
        }
        use ProtocolFailure::*;
        let code = match response.code {
            InvalidRequest => "invalid_request",
            Unauthenticated => "unauthenticated",
            Forbidden => "forbidden",
            Conflict => "conflict",
            TooLarge => "too_large",
            UnsupportedVersion => "unsupported_version",
            Overloaded => "overloaded",
            Unavailable => "unavailable",
        };
        encode(&Failure { code }, MAX_ENROLLMENT_BYTES)
    }

    #[cfg(test)]
    std::thread_local! {
        /// Count field destruction without observing freed secret storage.
        static MATERIAL_DROPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[cfg(test)]
    impl Drop for EncodedKeyMaterial {
        /// Observe field destruction without examining freed secret bytes.
        fn drop(&mut self) {
            MATERIAL_DROPS.with(|drops| drops.set(drops.get() + 1));
            // The Zeroizing field is dropped immediately after this test observer.
        }
    }

    /// Delta state transitions and replay protection against canonical content.
    #[cfg(test)]
    mod delta_tests {
        use super::*;

        /// Mixed member edits bind the base, target hash, and advancing cursor.
        #[test]
        fn delta_add_remove_update_hash_and_replay() {
            let mut base = decode_publication(include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/publication.json"
            )))
            .unwrap();
            base.sequence.0 = 1;
            base.membership_version.0 = 1;
            let mut next = base.clone();
            next.sequence.0 += 1;
            next.membership_version.0 += 1;
            next.members[0].shares = NonZeroU32::new(9).unwrap();
            let removed = next.members.pop().unwrap().node.0;
            let mut added = next.members[0].clone();
            added.node = NodeId("77777777-7777-4777-8777-777777777777".into());
            next.members.push(added);
            let dto = dto(&next).unwrap();
            let mut delta = serde_json::json!({
                "delta_version":3,"cluster":base.cluster.0,"base_sequence":base.sequence.0.to_string(),
                "base_hash":content_hash(&base).unwrap(),"sequence":next.sequence.0.to_string(),
                "membership_version":next.membership_version.0.to_string(),"content_hash":content_hash(&next).unwrap(),
                "upsert_members":dto.members,"remove_members":[removed],"caches":dto.caches,
                "pools":dto.pools
            });
            let bytes = serde_json::to_vec(&delta).unwrap();
            assert_eq!(
                content_hash(&apply_delta(&base, &bytes).unwrap()).unwrap(),
                content_hash(&next).unwrap()
            );
            assert!(apply_delta(&next, &bytes).is_err());
            let base_hash = content_hash(&base).unwrap();
            let (decoded, hash) =
                decode_publication_response(&bytes, Some((&base, &base_hash))).unwrap();
            assert_eq!(hash, content_hash(&next).unwrap());
            assert_eq!(content_hash(&decoded).unwrap(), hash);
            // Without a base, a delta is not a valid full image.
            assert!(decode_publication_response(&bytes, None).is_err());
            // A delta against the wrong base is refused.
            let next_hash = content_hash(&next).unwrap();
            assert!(decode_publication_response(&bytes, Some((&next, &next_hash))).is_err());
            // A full image dispatches to full decode even with a base.
            let full = serde_json::to_vec(&dto).unwrap();
            let (decoded, hash) =
                decode_publication_response(&full, Some((&base, &base_hash))).unwrap();
            assert_eq!(hash, next_hash);
            assert_eq!(decoded.sequence.0, next.sequence.0);
            assert_eq!(
                decode_publication_response(&full, None).unwrap().1,
                next_hash
            );
            // An oversized delta keeps the delta byte bound.
            let mut padded = bytes.clone();
            padded.resize(MAX_DELTA_BYTES + 1, b' ');
            assert!(matches!(
                decode_publication_response(&padded, Some((&base, &base_hash))),
                Err(Error::Overloaded)
            ));
            delta["content_hash"] = "00".repeat(32).into();
            assert!(apply_delta(&base, &serde_json::to_vec(&delta).unwrap()).is_err());
        }
    }

    /// Cross-language fixture contracts and boundary-sized wire records.
    #[cfg(test)]
    mod contract_tests {
        use super::*;
        use crate::control::canonical_socket_paths;
        use sha2::{Digest, Sha256};

        /// Shared contract fixtures retained from the original Go implementation.
        const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/");

        /// Canonical publication content and membership match Go's exact bytes.
        #[test]
        fn shared_publication_vectors() {
            let p = decode_publication(fixture("publication.json").as_slice()).unwrap();
            let (content, membership) = canonical_content(&p).unwrap();
            assert_eq!(content, fixture("content.json"));
            assert_eq!(membership, fixture("membership.json"));
            let hashes: Value = serde_json::from_slice(&fixture("hashes.json")).unwrap();
            let (ph, mh) = content_hashes(&p).unwrap();
            assert_eq!(ph, hashes["content"]);
            assert_eq!(mh, hashes["membership"]);
            let b = encode_publication(&p).unwrap();
            assert_eq!(b, round_trip("publication.json", &b).unwrap());
        }

        /// Prefills round-trip, canonicalize nested prefixes, omit when empty, and reject invalid targets.
        #[test]
        fn prefill_round_trip_canonicalization_delta_and_validation() {
            let mut base = decode_publication(&fixture("publication.json")).unwrap();
            base.sequence.0 = 1;
            base.membership_version.0 = 1;
            assert!(base.prefills.is_empty());
            let base_bytes = encode_publication(&base).unwrap();
            assert!(
                !String::from_utf8(base_bytes.clone())
                    .unwrap()
                    .contains("\"prefills\"")
            );

            let url = crate::control::AzureContainerUrl::parse(
                "https://acct.blob.core.windows.net/models",
            )
            .unwrap();
            base.caches[0].origin = Some(crate::control::OriginDefinition::azure(
                url,
                crate::control::AzureCredential::Anonymous,
            ));
            let (origin_content, origin_membership) = content_hashes(&base).unwrap();

            let mut next = base.clone();
            next.sequence.0 += 1;
            next.prefills = vec![PrefillDefinition {
                id: PrefillId("99999999-9999-4999-8999-999999999999".into()),
                namespace: "team-a".into(),
                name: "llama.weights".into(),
                generation: 3,
                cache: next.caches[0].id.clone(),
                prefixes: vec![
                    "models/llama/70b/".into(),
                    "datasets/".into(),
                    "models/llama/".into(),
                ],
            }];
            let normalized = validate_publication(&next).unwrap();
            assert_eq!(
                normalized.prefills[0].prefixes,
                vec!["datasets/".to_string(), "models/llama/".to_string()]
            );

            let encoded = encode_publication(&next).unwrap();
            let decoded = decode_publication(&encoded).unwrap();
            assert_eq!(decoded.prefills, normalized.prefills);
            let (prefill_content, prefill_membership) = content_hashes(&next).unwrap();
            assert_ne!(prefill_content, origin_content);
            assert_eq!(prefill_membership, origin_membership);

            // Delta carries prefills when non-empty and clears them when omitted.
            let next_dto = dto(&next).unwrap();
            let delta = serde_json::to_vec(&serde_json::json!({
                "delta_version": DELTA_VERSION,
                "cluster": base.cluster.0,
                "base_sequence": base.sequence.0.to_string(),
                "base_hash": content_hash(&base).unwrap(),
                "sequence": next.sequence.0.to_string(),
                "membership_version": next.membership_version.0.to_string(),
                "content_hash": content_hash(&next).unwrap(),
                "upsert_members": [],
                "remove_members": [],
                "caches": next_dto.caches,
                "pools": next_dto.pools,
                "prefills": next_dto.prefills,
            }))
            .unwrap();
            assert_eq!(
                apply_delta(&base, &delta).unwrap().prefills,
                normalized.prefills
            );

            let mut cleared = next.clone();
            cleared.sequence.0 += 1;
            cleared.prefills.clear();
            let cleared_dto = dto(&cleared).unwrap();
            let clear_delta = serde_json::to_vec(&serde_json::json!({
                "delta_version": DELTA_VERSION,
                "cluster": next.cluster.0,
                "base_sequence": next.sequence.0.to_string(),
                "base_hash": content_hash(&next).unwrap(),
                "sequence": cleared.sequence.0.to_string(),
                "membership_version": cleared.membership_version.0.to_string(),
                "content_hash": content_hash(&cleared).unwrap(),
                "upsert_members": [],
                "remove_members": [],
                "caches": cleared_dto.caches,
                "pools": cleared_dto.pools,
            }))
            .unwrap();
            assert!(
                apply_delta(&next, &clear_delta)
                    .unwrap()
                    .prefills
                    .is_empty()
            );

            // Reject non-Azure cache, passthrough cache, unknown cache, generation 0, and bad prefixes.
            let mut no_origin = next.clone();
            no_origin.caches[0].origin = None;
            assert!(validate_publication(&no_origin).is_err());

            let mut passthrough = next.clone();
            passthrough.caches[0].mode = CacheMode::PassthroughPeers;
            assert!(validate_publication(&passthrough).is_err());

            let mut unknown_cache = next.clone();
            unknown_cache.prefills[0].cache =
                CacheId("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".into());
            assert!(validate_publication(&unknown_cache).is_err());

            let mut zero_gen = next.clone();
            zero_gen.prefills[0].generation = 0;
            assert!(validate_publication(&zero_gen).is_err());

            let mut empty_prefix = next.clone();
            empty_prefix.prefills[0].prefixes = vec!["".into()];
            assert!(validate_publication(&empty_prefix).is_err());

            // Reject explicit null and non-canonical prefix order on the wire.
            let encoded_str = String::from_utf8(encoded).unwrap();
            let non_canonical = encoded_str.replace(
                "[\"datasets/\",\"models/llama/\"]",
                "[\"models/llama/\",\"datasets/\"]",
            );
            assert_ne!(non_canonical, encoded_str);
            assert!(decode_publication(non_canonical.as_bytes()).is_err());

            let null_prefills = String::from_utf8(base_bytes).unwrap().replacen(
                "\"pools\":",
                "\"prefills\":null,\"pools\":",
                1,
            );
            assert!(decode_publication(null_prefills.as_bytes()).is_err());
        }

        /// Origins round trip, are omitted when absent, and are validated on decode.
        #[test]
        fn cache_origin_round_trip_omission_and_validation() {
            let raw = fixture("publication.json");
            let p = decode_publication(&raw).unwrap();
            assert!(p.caches.iter().all(|c| c.origin.is_none()));
            let (base_content, base_membership) = content_hashes(&p).unwrap();
            let base_bytes = encode_publication(&p).unwrap();
            assert!(
                !String::from_utf8(base_bytes.clone())
                    .unwrap()
                    .contains("origin\":{")
            );

            let url = crate::control::AzureContainerUrl::parse(
                "https://acct.blob.core.windows.net/models",
            )
            .unwrap();
            let guid = "0123abcd-0123-4abc-89ab-0123456789ab".to_string();
            for credential in [
                crate::control::AzureCredential::Anonymous,
                crate::control::AzureCredential::ManagedIdentity { client_id: None },
                crate::control::AzureCredential::ManagedIdentity {
                    client_id: Some(guid.clone()),
                },
                crate::control::AzureCredential::WorkloadIdentity {
                    client_id: guid.clone(),
                    tenant_id: guid.clone(),
                },
            ] {
                let mut next = p.clone();
                let mut origin = crate::control::OriginDefinition::azure(url.clone(), credential);
                origin.metadata_ttl = Duration::from_millis(1500);
                next.caches[0].origin = Some(origin);
                let b = encode_publication(&next).unwrap();
                assert_eq!(decode_publication(&b).unwrap().caches, next.caches);
                assert_eq!(validate_publication(&next).unwrap().caches, next.caches);
                let (content, membership) = content_hashes(&next).unwrap();
                assert_ne!(content, base_content);
                assert_eq!(membership, base_membership);
                // Removing the origin restores the original bytes and hash.
                next.caches[0].origin = None;
                assert_eq!(encode_publication(&next).unwrap(), base_bytes);
                assert_eq!(content_hashes(&next).unwrap().0, base_content);
            }

            let mut next = p.clone();
            next.caches[0].origin = Some(crate::control::OriginDefinition::azure(
                url.clone(),
                crate::control::AzureCredential::WorkloadIdentity {
                    client_id: guid.clone(),
                    tenant_id: guid.clone(),
                },
            ));
            let text = String::from_utf8(encode_publication(&next).unwrap()).unwrap();
            let exact = format!(
                "\"origin\":{{\"azure\":{{\"containerURL\":\"https://acct.blob.core.windows.net/models\",\"credential\":{{\"workloadIdentity\":{{\"clientID\":\"{guid}\",\"tenantID\":\"{guid}\"}}}}}},\"metadataTTLMillis\":3600000,\"requestTimeoutMillis\":60000,\"maxConcurrentRequests\":512}}"
            );
            assert!(text.contains(&exact), "{text}");
            // Not opted in: the flag is omitted and older parsers accept it.
            assert!(!text.contains("metadataImmutable"), "{text}");

            // Opted in: the flag round-trips and changes canonical content.
            next.caches[0].origin.as_mut().unwrap().metadata_immutable = true;
            let b = encode_publication(&next).unwrap();
            let opted_in = String::from_utf8(b.clone()).unwrap();
            assert!(
                opted_in.contains(",\"metadataImmutable\":true"),
                "{opted_in}"
            );
            assert_eq!(decode_publication(&b).unwrap().caches, next.caches);
            assert_ne!(content_hashes(&next).unwrap().0, base_content);

            // Invalid in-process definitions are rejected by encode and validate.
            let mut bad = next.clone();
            bad.caches[0].origin = Some(crate::control::OriginDefinition::azure(
                crate::control::AzureContainerUrl::parse("http://acct/models").unwrap(),
                crate::control::AzureCredential::ManagedIdentity { client_id: None },
            ));
            assert!(encode_publication(&bad).is_err());
            assert!(validate_publication(&bad).is_err());

            // Invalid wire origins are rejected by decode.
            let good = text.clone();
            for (from, to) in [
                (
                    "https://acct.blob.core.windows.net/models",
                    "https://acct.blob.core.windows.net/Models",
                ),
                (
                    "https://acct.blob.core.windows.net/models",
                    "http://acct.blob.core.windows.net/models",
                ),
                (
                    "\"requestTimeoutMillis\":60000",
                    "\"requestTimeoutMillis\":0",
                ),
                (
                    "\"maxConcurrentRequests\":512",
                    "\"maxConcurrentRequests\":0",
                ),
                (
                    "\"maxConcurrentRequests\":512",
                    "\"maxConcurrentRequests\":65537",
                ),
                (
                    "\"maxConcurrentRequests\":512",
                    "\"maxConcurrentRequests\":512,\"extra\":1",
                ),
                (
                    "{\"workloadIdentity\"",
                    "{\"anonymous\":{},\"workloadIdentity\"",
                ),
                ("\"workloadIdentity\"", "\"secretRef\""),
                (&format!("\"clientID\":\"{guid}\""), "\"clientID\":\"x\""),
                (",\"metadataTTLMillis\":3600000", ""),
            ] {
                let bad = good.replace(from, to);
                assert_ne!(bad, good, "{from}");
                assert!(decode_publication(bad.as_bytes()).is_err(), "{to}");
            }
            assert!(decode_publication(good.as_bytes()).is_ok());
        }

        /// Cache priority is required, bounded, and part of canonical content.
        #[test]
        fn cache_priority_round_trip_bounds_and_hashes() {
            let raw = String::from_utf8(fixture("publication.json")).unwrap();
            let p = decode_publication(raw.as_bytes()).unwrap();
            assert_eq!(p.caches[0].priority, 250);
            let (base_content, base_membership) = content_hashes(&p).unwrap();
            for priority in [
                0,
                crate::control::DEFAULT_PRIORITY,
                crate::control::MAX_PRIORITY,
            ] {
                let mut next = p.clone();
                next.caches[0].priority = priority;
                let b = encode_publication(&next).unwrap();
                assert!(
                    String::from_utf8(b.clone())
                        .unwrap()
                        .contains(&format!("\"priority\":{priority}}}"))
                );
                assert_eq!(decode_publication(&b).unwrap().caches, next.caches);
                let (content, membership) = content_hashes(&next).unwrap();
                assert_ne!(content, base_content);
                assert_eq!(membership, base_membership);
            }
            let mut over = p.clone();
            over.caches[0].priority = crate::control::MAX_PRIORITY + 1;
            assert!(encode_publication(&over).is_err());
            assert!(validate_publication(&over).is_err());
            assert!(canonical_content(&over).is_err());
            for bad in [
                "",
                ",\"priority\":1001",
                ",\"priority\":-1",
                ",\"priority\":null",
                ",\"priority\":\"250\"",
                ",\"priority\":250.0",
                ",\"priority\":65536",
            ] {
                let changed = raw.replacen(",\"priority\":250", bad, 1);
                assert_ne!(changed, raw);
                assert!(decode_publication(changed.as_bytes()).is_err(), "{bad}");
            }
        }

        /// Site additions, changes, and removals agree with Go and reject replay.
        #[test]
        fn shared_site_vectors() {
            // Content and membership hashes are SHA-256 of the canonical bytes.
            // JSON strings preserve canonical field ordering for byte-for-byte comparisons.
            /// One Go-produced site transition with canonical bytes and hashes.
            #[derive(Deserialize)]
            struct SiteVector {
                name: String,

                site: String,

                publication: String,

                content: String,

                membership: String,

                content_hash: String,

                membership_hash: String,

                delta: Option<String>,
            }
            let vectors: Vec<SiteVector> =
                serde_json::from_slice(&fixture("site-vectors.json")).unwrap();
            assert_eq!(vectors.len(), 4);
            let base = decode_publication(&fixture("publication.json")).unwrap();
            let mut previous = None;
            for (i, (name, site)) in [
                ("absent", ""),
                ("added", "Site_1.west-2"),
                ("changed", "Site_2.east-1"),
                ("removed", ""),
            ]
            .into_iter()
            .enumerate()
            {
                let v = &vectors[i];
                assert_eq!(v.name, name);
                assert_eq!(v.site, site);
                let bytes = v.publication.as_bytes();
                let p = decode_publication(bytes).unwrap();
                let mut want = base.clone();
                want.sequence.0 = (i + 1) as u64;
                want.membership_version.0 = (i + 1) as u64;
                want.members[0].site = site.into();
                assert_eq!(encode_publication(&want).unwrap(), bytes, "{name}");
                assert_eq!(encode_publication(&p).unwrap(), bytes, "{name}");
                let (content, membership) = canonical_content(&p).unwrap();
                assert_eq!(content, v.content.as_bytes(), "{name}");
                assert_eq!(membership, v.membership.as_bytes(), "{name}");
                let (ph, mh) = content_hashes(&p).unwrap();
                assert_eq!(ph, v.content_hash, "{name}");
                assert_eq!(mh, v.membership_hash, "{name}");
                if let Some(base) = &previous {
                    assert_ne!(ph, vectors[i - 1].content_hash);
                    assert_ne!(mh, vectors[i - 1].membership_hash);
                    let delta = v.delta.as_ref().unwrap().as_bytes();
                    let applied = apply_delta(base, delta).unwrap();
                    assert_eq!(encode_publication(&applied).unwrap(), bytes, "{name}");
                    let mut d: Value = serde_json::from_slice(delta).unwrap();
                    assert_eq!(d["upsert_members"].as_array().unwrap().len(), 1);
                    assert!(d["remove_members"].as_array().unwrap().is_empty());
                    assert_eq!(d["upsert_members"][0]["site"], site);
                    d["upsert_members"][0]["site"] = "tampered-site".into();
                    assert_eq!(
                        apply_delta(base, &serde_json::to_vec(&d).unwrap()).err(),
                        Some(Error::Replay),
                        "Site is bound to the target hash: {name}"
                    );
                    d["upsert_members"][0]["site"] = "-invalid".into();
                    assert_eq!(
                        apply_delta(base, &serde_json::to_vec(&d).unwrap()).err(),
                        Some(Error::InvalidRequest),
                        "Invalid site syntax is rejected before the target hash: {name}"
                    );
                    let mut wrong_base = base.clone();
                    wrong_base.members[0].site = "stale-site".into();
                    assert_eq!(apply_delta(&wrong_base, delta).err(), Some(Error::Replay));
                    assert_eq!(apply_delta(&p, delta).err(), Some(Error::Replay));
                } else {
                    assert!(v.delta.is_none());
                }
                previous = Some(p);
            }
            assert_eq!(vectors[0].content, vectors[3].content);
            assert_eq!(vectors[0].membership, vectors[3].membership);
            assert_eq!(vectors[0].content_hash, vectors[3].content_hash);
            assert_eq!(vectors[0].membership_hash, vectors[3].membership_hash);
        }

        /// Site spelling, empty values, and type rejection remain hash-visible.
        #[test]
        fn site_wire_defaults_validation_and_hashes() {
            let mut p = decode_publication(&fixture("publication.json")).unwrap();
            assert!(p.members.iter().all(|m| m.site.is_empty()));
            let without_site = encode_publication(&p).unwrap();
            assert!(
                String::from_utf8(without_site.clone())
                    .unwrap()
                    .contains("\"site\"")
            );
            let original = content_hashes(&p).unwrap();
            for site in ["west", "Site_1.west-2", &"A".repeat(63)] {
                p.members[0].site = site.into();
                let encoded = encode_publication(&p).unwrap();
                assert_eq!(decode_publication(&encoded).unwrap().members[0].site, site);
                let changed = content_hashes(&p).unwrap();
                assert_ne!(changed.0, original.0);
                assert_ne!(changed.1, original.1);
            }
            for site in ["-a", "a-", "a_", ".a", "a/b", "é", &"a".repeat(64)] {
                p.members[0].site = site.into();
                assert_eq!(encode_publication(&p), Err(Error::InvalidRequest));
                let mut json: Value = serde_json::from_slice(&without_site).unwrap();
                json["members"][0]["site"] = site.into();
                assert!(decode_publication(&serde_json::to_vec(&json).unwrap()).is_err());
            }
            p.members[0].site.clear();
            assert_eq!(encode_publication(&p).unwrap(), without_site);
            for value in ["null", "1", "true", "[]", "{}", "\"a\",\"site\":\"b\""] {
                let raw = String::from_utf8(without_site.clone()).unwrap().replacen(
                    "\"site\":\"\"",
                    &format!("\"site\":{value}"),
                    1,
                );
                assert!(decode_publication(raw.as_bytes()).is_err(), "{value}");
            }
        }

        /// Enrollment and key bundles retain exact canonical fixture bytes.
        #[test]
        fn shared_bootstrap_and_bundle_vectors() {
            for name in [
                "bootstrap-request.json",
                "bootstrap-response.json",
                "bundle.json",
            ] {
                let b = fixture(name);
                assert_eq!(round_trip(name, &b).unwrap(), b, "{name}");
            }
        }

        /// An older schema reports the version mismatch before typed decoding
        /// rejects fields that schema has since removed.
        #[test]
        fn enrollment_response_schema_mismatch_precedes_unknown_fields() {
            let current = fixture("bootstrap-response.json");

            let mut older: Value = serde_json::from_slice(&current).unwrap();
            older["schema_version"] = serde_json::json!(SCHEMA_VERSION - 1);
            older["block_devices"] = serde_json::json!("^nvme-.*$");
            assert_eq!(
                decode_enrollment_response(&serde_json::to_vec(&older).unwrap()).err(),
                Some(Error::IncompatibleMembership)
            );

            let mut unknown: Value = serde_json::from_slice(&current).unwrap();
            unknown["block_devices"] = serde_json::json!("^nvme-.*$");
            assert_eq!(
                decode_enrollment_response(&serde_json::to_vec(&unknown).unwrap()).err(),
                Some(Error::InvalidRequest)
            );

            for version in [Value::Null, serde_json::json!("3"), serde_json::json!(3.0)] {
                let mut malformed: Value = serde_json::from_slice(&current).unwrap();
                malformed["schema_version"] = version;
                assert_eq!(
                    decode_enrollment_response(&serde_json::to_vec(&malformed).unwrap()).err(),
                    Some(Error::InvalidRequest)
                );
            }

            let mut missing: Value = serde_json::from_slice(&current).unwrap();
            missing.as_object_mut().unwrap().remove("schema_version");
            assert_eq!(
                decode_enrollment_response(&serde_json::to_vec(&missing).unwrap()).err(),
                Some(Error::InvalidRequest)
            );
        }

        /// NIC limits count physical ports, permit shared rails, and normalize order.
        #[test]
        fn physical_nic_bounds_repeated_rails_and_bootstrap_canonical_order() {
            let mut p = decode_publication(&fixture("publication.json")).unwrap();
            let nic = |device: String| RailMapping {
                device,
                port: 255,
                rail: RailId(65535),
                gid: Some([0xab; 16]),
                numa_node: Some(u32::MAX as usize),
            };
            p.members[0].rails = (0..64).rev().map(|i| nic(format!("mlx5_{i:02}"))).collect();
            let encoded = encode_publication(&p).unwrap();
            let decoded = decode_publication(&encoded).unwrap();
            assert_eq!(decoded.members[0].rails.len(), 64);
            assert_eq!(decoded.members[0].rails[0].device, "mlx5_00");
            assert_eq!(p.members[0].rails[0].device, "mlx5_63");
            let mut request =
                decode_enrollment_request(&fixture("bootstrap-request.json")).unwrap();
            request.rdma_nics = p.members[0].rails.clone();
            let encoded = encode_enrollment_request(&request).unwrap();
            assert_eq!(
                decode_enrollment_request(&encoded).unwrap().rdma_nics[0].device,
                "mlx5_00"
            );
            for (field, value) in [
                ("gid", serde_json::json!("")),
                ("gid", Value::Null),
                ("gid", serde_json::json!("AB".repeat(16))),
                ("numa_node", Value::Null),
                ("port", serde_json::json!(0)),
                ("port", serde_json::json!(256)),
            ] {
                let mut value_json: Value = serde_json::from_slice(&encoded).unwrap();
                value_json["rdma_nics"][0][field] = value;
                assert!(
                    decode_enrollment_request(&serde_json::to_vec(&value_json).unwrap()).is_err()
                );
            }
            p.members[0].rails.push(nic("extra".into()));
            assert_eq!(encode_publication(&p), Err(Error::Overloaded));
            request.rdma_nics.push(nic("extra".into()));
            assert_eq!(encode_enrollment_request(&request), Err(Error::Overloaded));
        }

        /// Shared malformed records retain the exact cross-language error categories.
        #[test]
        fn shared_rejection_vectors() {
            let cases: Value = serde_json::from_slice(&fixture("rejections.json")).unwrap();
            for case in cases.as_array().unwrap() {
                let name = case["name"].as_str().unwrap();
                let file = case["file"].as_str().unwrap();
                let input = String::from_utf8(fixture(file)).unwrap();
                let mutated = input.replacen(
                    case["old"].as_str().unwrap(),
                    case["new"].as_str().unwrap(),
                    1,
                );
                assert_ne!(input, mutated, "mutation did not match: {name}");
                // The client maps wire version and size failures to its local error domain.
                let expected = match case["code"].as_str().unwrap() {
                    "unsupported_version" => Error::IncompatibleMembership,
                    "too_large" => Error::Overloaded,
                    "invalid_request" => Error::InvalidRequest,
                    code => panic!("unexpected rejection code: {code}"),
                };
                assert_eq!(
                    round_trip(file, mutated.as_bytes()).err(),
                    Some(expected),
                    "{name}"
                );
            }
        }

        /// Hashes ignore ordering and cursors but bind cache and endpoint changes.
        #[test]
        fn hash_semantics() {
            let mut p = decode_publication(fixture("publication.json").as_slice()).unwrap();
            let hashes = content_hashes(&p).unwrap();
            p.sequence.0 = 0;
            p.membership_version.0 = 0;
            p.members.reverse();
            p.members[0].rails.reverse();
            assert_eq!(content_hashes(&p).unwrap(), hashes);
            assert_eq!(p.members[0].rails[0].rail.0, 65535, "caller input mutated");
            p.caches[0].name = "cache-b".into();
            (p.caches[0].client_socket, p.caches[0].origin_socket) =
                canonical_socket_paths("cache-b").unwrap();
            let changed = content_hashes(&p).unwrap();
            assert_ne!(changed.0, hashes.0);
            assert_eq!(changed.1, hashes.1);
            p.members[0].peer_endpoint = "[2001:db8::2]:7443".into();
            let endpoint = content_hashes(&p).unwrap();
            assert_ne!(endpoint.0, changed.0);
            assert_ne!(endpoint.1, changed.1);
        }

        /// Locally constructed publications follow the same validation as wire input.
        #[test]
        fn local_publications_share_wire_validation_and_normalization() {
            let original = decode_publication(&fixture("publication.json")).unwrap();
            let mut unsorted = original.clone();
            unsorted.members.reverse();
            for member in &mut unsorted.members {
                member.rails.reverse();
            }
            let normalized = validate_publication(&unsorted).unwrap();
            assert_eq!(
                encode_publication(&normalized).unwrap(),
                encode_publication(&original).unwrap()
            );
            for mutation in 0..8 {
                let mut candidate = original.clone();
                match mutation {
                    0 => candidate.schema_version += 1,
                    1 => candidate.cluster.0 = "invalid".into(),
                    2 => candidate.sequence.0 = 0,
                    3 => candidate.membership_version.0 = 0,
                    4 => candidate.members.push(candidate.members[0].clone()),
                    5 => candidate.members[0].peer_endpoint = "host:443".into(),
                    6 => {
                        let member = candidate
                            .members
                            .iter_mut()
                            .find(|m| !m.rails.is_empty())
                            .unwrap();
                        let duplicate = member.rails[0].clone();
                        member.rails.push(duplicate);
                    }
                    _ => candidate.caches[0].client_socket = "/unexpected/socket".into(),
                }
                let bytes = encode(&dto(&candidate).unwrap(), MAX_PUBLICATION_BYTES).unwrap();
                let expected = decode_publication(&bytes).err();
                assert!(expected.is_some(), "mutation {mutation}");
                assert_eq!(
                    validate_publication(&candidate).err(),
                    expected,
                    "mutation {mutation}"
                );
                assert_eq!(
                    encode_publication(&candidate).err(),
                    expected,
                    "mutation {mutation}"
                );
            }
        }

        /// Exact byte limits succeed while malformed or oversized documents fail.
        #[test]
        fn byte_bounds_and_malformed_documents() {
            for (name, max) in [
                ("publication.json", MAX_PUBLICATION_BYTES),
                ("bootstrap-request.json", MAX_ENROLLMENT_BYTES),
                ("bootstrap-response.json", MAX_ENROLLMENT_BYTES),
                ("bundle.json", MAX_BUNDLE_BYTES),
            ] {
                let b = fixture(name);
                let mut padded = b.clone();
                padded.resize(max, b' ');
                assert!(round_trip(name, &padded).is_ok(), "exact bound {name}");
                padded.push(b' ');
                assert_eq!(round_trip(name, &padded).err(), Some(Error::Overloaded));
                for bad in [
                    Vec::new(),
                    b"null".to_vec(),
                    b"[]".to_vec(),
                    b[..b.len() - 1].to_vec(),
                    [b.as_slice(), b"{}"].concat(),
                    [b.as_slice(), &[0xff]].concat(),
                    format!("{}{}", "[".repeat(1000), "]".repeat(1000)).into_bytes(),
                ] {
                    assert_eq!(
                        round_trip(name, &bad).err(),
                        Some(Error::InvalidRequest),
                        "{name}"
                    );
                }
            }
            // Runtime decoders accept already bounded byte slices, not Read adapters.
            let source = vec![0; MAX_ENROLLMENT_BYTES * 10];
            assert_eq!(
                decode_enrollment_request(&source).err(),
                Some(Error::Overloaded)
            );
        }

        /// Socket names, membership counts, and error codes retain strict bounds.
        #[test]
        fn path_member_and_enum_bounds() {
            for name in [
                ".",
                "..",
                "a/b",
                "a\\b",
                "a\0b",
                "A",
                "-a",
                "a-",
                "a..b",
                &"a".repeat(64),
            ] {
                assert!(canonical_socket_paths(name).is_err());
            }
            let name = format!("{}.{}", "a".repeat(63), "b".repeat(18));
            assert_eq!(
                canonical_socket_paths(&name).unwrap().0.as_os_str().len(),
                107
            );
            assert!(canonical_socket_paths(&(name + "b")).is_err());
            let mut p = decode_publication(fixture("publication.json").as_slice()).unwrap();
            p.members.resize(MAX_MEMBERS + 1, p.members[0].clone());
            assert_eq!(encode_publication(&p).err(), Some(Error::Overloaded));
            for code in [
                "invalid_request",
                "unauthenticated",
                "forbidden",
                "conflict",
                "too_large",
                "unsupported_version",
                "overloaded",
                "unavailable",
            ] {
                let b = format!(r#"{{"code":"{code}"}}"#);
                assert_eq!(
                    encode_error(&decode_error(b.as_bytes()).unwrap()).unwrap(),
                    b.as_bytes()
                );
            }
            assert!(decode_error(br#"{"code":"future"}"#.as_slice()).is_err());
        }

        /// The maximum accepted membership round-trips; one additional member fails.
        #[test]
        fn maximum_membership() {
            let mut p = decode_publication(fixture("publication.json").as_slice()).unwrap();
            p.members = (0..MAX_MEMBERS)
                .map(|i| Member {
                    node: NodeId(format!("{i:08x}-1111-4111-8111-111111111111")),
                    shares: NonZeroU32::new(1).unwrap(),
                    peer_endpoint: "192.0.2.1:1".into(),
                    rails: vec![],
                    site: String::new(),
                })
                .collect();
            let b = encode_publication(&p).unwrap();
            assert_eq!(
                decode_publication(b.as_slice()).unwrap().members.len(),
                MAX_MEMBERS
            );
            let mut dto = dto(&p).unwrap();
            let extra: MemberDto =
                serde_json::from_value(serde_json::to_value(&dto.members[0]).unwrap()).unwrap();
            dto.members.push(extra);
            let b = encode(&dto, MAX_PUBLICATION_BYTES).unwrap();
            assert_eq!(
                decode_publication(b.as_slice()).err(),
                Some(Error::Overloaded)
            );
        }

        /// Pools round-trip canonically and enforce exact cache coverage.
        #[test]
        fn pool_validation_and_canonical_order() {
            let base = decode_publication(&fixture("publication.json")).unwrap();
            assert_eq!(
                base.pools,
                vec![Pool {
                    id: PoolId::default_pool(),
                    rank: 250,
                    members: None,
                    caches: vec![base.caches[0].id.clone()],
                }]
            );
            let sel = |n: char| PoolId(format!("sel-{}", n.to_string().repeat(32)));
            let mut two = base.clone();
            two.caches.push(two.caches[0].clone());
            two.caches[1].id = CacheId("55555555-5555-4555-8555-555555555555".into());
            two.caches[1].name = "cache-b".into();
            (two.caches[1].client_socket, two.caches[1].origin_socket) =
                canonical_socket_paths("cache-b").unwrap();
            two.pools.insert(
                0,
                Pool {
                    id: sel('f'),
                    rank: (1 << 32) | 9,
                    members: Some(vec![0, 1]),
                    caches: vec![two.caches[1].id.clone()],
                },
            );
            let encoded = encode_publication(&two).unwrap();
            let decoded = decode_publication(&encoded).unwrap();
            assert_eq!(decoded.pools[0].id, PoolId::default_pool());
            assert_eq!(decoded.pools[1], two.pools[0]);
            assert!(
                String::from_utf8(encoded.clone())
                    .unwrap()
                    .contains("{\"id\":\"default\",\"rank\":250,\"caches\"")
            );
            let mut reordered = two.clone();
            reordered.pools.reverse();
            assert_eq!(encode_publication(&reordered).unwrap(), encoded);
            type Mutation = Box<dyn Fn(&mut Publication)>;
            let mutations: Vec<Mutation> = vec![
                Box::new(|p| p.pools[0].id = PoolId("sel-".into())),
                Box::new(|p| p.pools[0].id = PoolId(format!("sel-{}", "A".repeat(32)))),
                Box::new(|p| p.pools[0].id = PoolId(format!("sel-{}", "a".repeat(31)))),
                Box::new(|p| p.pools[0].id = PoolId("other".into())),
                Box::new(|p| p.pools[0].id = PoolId::default_pool()),
                Box::new(|p| p.pools[0].members = None),
                Box::new(|p| p.pools[1].members = Some(vec![])),
                Box::new(|p| p.pools[0].members = Some(vec![1, 0])),
                Box::new(|p| p.pools[0].members = Some(vec![0, 0])),
                Box::new(|p| p.pools[0].members = Some(vec![2])),
                Box::new(|p| p.pools[0].caches.clear()),
                Box::new(|p| {
                    let c = p.pools[0].caches[0].clone();
                    p.pools[1].caches.push(c);
                }),
                Box::new(|p| {
                    p.pools[0].caches[0] = CacheId("66666666-6666-4666-8666-666666666666".into())
                }),
                Box::new(|p| {
                    p.pools.remove(0);
                }),
                Box::new(|p| p.pools.clear()),
            ];
            for (i, mutate) in mutations.iter().enumerate() {
                let mut candidate = two.clone();
                mutate(&mut candidate);
                assert_eq!(
                    validate_publication(&candidate).err(),
                    Some(Error::InvalidRequest),
                    "mutation {i}"
                );
                let bytes = encode(&dto(&candidate).unwrap(), MAX_PUBLICATION_BYTES).unwrap();
                assert_eq!(
                    decode_publication(&bytes).err(),
                    Some(Error::InvalidRequest),
                    "mutation {i}"
                );
            }
            let raw = String::from_utf8(encoded).unwrap();
            for (old, new) in [
                (",\"rank\":250", ""),
                (",\"rank\":250", ",\"rank\":-1"),
                (",\"rank\":250", ",\"rank\":2.5"),
                ("\"rank\":250,", "\"rank\":250,\"members\":null,"),
                ("\"rank\":250,", "\"rank\":250,\"future\":0,"),
                ("\"members\":[0,1]", "\"members\":[0,-1]"),
                (",\"pools\":[", ",\"pools\":null,\"x\":["),
            ] {
                let changed = raw.replacen(old, new, 1);
                assert_ne!(changed, raw, "{new}");
                assert!(decode_publication(changed.as_bytes()).is_err(), "{new}");
            }
            let mut no_pools: Value = serde_json::from_str(&raw).unwrap();
            no_pools.as_object_mut().unwrap().remove("pools");
            assert!(decode_publication(&serde_json::to_vec(&no_pools).unwrap()).is_err());
            // The page size is fixed by the protocol, not published.
            let mut paged: Value = serde_json::from_str(&raw).unwrap();
            paged["page_bytes"] = (16u64 << 20).into();
            assert!(decode_publication(&serde_json::to_vec(&paged).unwrap()).is_err());
        }

        /// The default pool helper covers every cache with the top priority.
        #[test]
        fn default_pool_helper() {
            let p = decode_publication(&fixture("publication.json")).unwrap();
            let mut q = p.clone();
            q.pools.clear();
            assert_eq!(q.with_default_pool().pools, p.pools);
            assert!(crate::control::default_pools(&[]).is_empty());
        }

        /// Membership bytes cover pools, so pool changes take a new version.
        #[test]
        fn membership_hash_covers_pools() {
            let mut p = decode_publication(&fixture("publication.json")).unwrap();
            let id = PoolId(format!("sel-{}", "0".repeat(32)));
            let base = content_hashes(&p).unwrap();
            // Moving the cache to a selector pool.
            p.pools[0] = Pool {
                id: id.clone(),
                rank: (1 << 32) | 250,
                members: Some(vec![0, 1]),
                caches: p.pools[0].caches.clone(),
            };
            let moved = content_hashes(&p).unwrap();
            assert_ne!(moved.0, base.0);
            assert_ne!(moved.1, base.1);
            // Changing the pool's members.
            p.pools[0].members = Some(vec![1]);
            let shrunk = content_hashes(&p).unwrap();
            assert_ne!(shrunk.0, moved.0);
            assert_ne!(shrunk.1, moved.1);
            // Changing the pool's rank.
            p.pools[0].rank += 1;
            let ranked = content_hashes(&p).unwrap();
            assert_ne!(ranked.1, shrunk.1);
            // Renaming the pool.
            p.pools[0].id = PoolId(format!("sel-{}", "1".repeat(32)));
            assert_ne!(content_hashes(&p).unwrap().1, ranked.1);
        }

        /// Deltas carry the target's full pool list and bind it to the hash.
        #[test]
        fn delta_replaces_pools() {
            let base = decode_publication(&fixture("publication.json")).unwrap();
            let mut next = base.clone();
            next.sequence.0 = base.sequence.0;
            let mut base = base;
            base.sequence.0 -= 1;
            next.membership_version.0 += 1;
            next.pools[0] = Pool {
                id: PoolId(format!("sel-{}", "a".repeat(32))),
                rank: (1 << 32) | 250,
                members: Some(vec![1]),
                caches: next.pools[0].caches.clone(),
            };
            let d = dto(&next).unwrap();
            let mut delta = serde_json::json!({
                "delta_version":3,"cluster":base.cluster.0,"base_sequence":base.sequence.0.to_string(),
                "base_hash":content_hash(&base).unwrap(),"sequence":next.sequence.0.to_string(),
                "membership_version":next.membership_version.0.to_string(),"content_hash":content_hash(&next).unwrap(),
                "upsert_members":[],"remove_members":[],"caches":d.caches,"pools":d.pools
            });
            let applied = apply_delta(&base, &serde_json::to_vec(&delta).unwrap()).unwrap();
            assert_eq!(applied.pools, next.pools);
            delta["pools"][0]["members"] = serde_json::json!([0]);
            assert_eq!(
                apply_delta(&base, &serde_json::to_vec(&delta).unwrap()).err(),
                Some(Error::Replay)
            );
            delta["pools"][0]["members"] = serde_json::json!([5]);
            assert_eq!(
                apply_delta(&base, &serde_json::to_vec(&delta).unwrap()).err(),
                Some(Error::InvalidRequest)
            );
            delta["pools"][0]["members"] = serde_json::json!([1]);
            delta["delta_version"] = 1.into();
            assert_eq!(
                apply_delta(&base, &serde_json::to_vec(&delta).unwrap()).err(),
                Some(Error::Replay)
            );
            delta["delta_version"] = 2.into();
            delta.as_object_mut().unwrap().remove("pools");
            assert_eq!(
                apply_delta(&base, &serde_json::to_vec(&delta).unwrap()).err(),
                Some(Error::InvalidRequest)
            );
        }

        /// Hash the two canonical byte views independently for fixture comparisons.
        fn content_hashes(p: &Publication) -> Result<(String, String)> {
            let (content, membership) = canonical_content(p)?;
            Ok((
                format!("{:x}", Sha256::digest(content)),
                format!("{:x}", Sha256::digest(membership)),
            ))
        }

        /// Read one shared fixture, removing only its optional final newline.
        fn fixture(name: &str) -> Vec<u8> {
            let mut b = std::fs::read(format!("{ROOT}{name}")).unwrap();
            if b.last() == Some(&b'\n') {
                b.pop();
            }
            b
        }

        /// Decode and re-encode the record family selected by the fixture name.
        fn round_trip(name: &str, b: &[u8]) -> Result<Vec<u8>> {
            match name {
                "publication.json" => encode_publication(&decode_publication(b)?),
                "bootstrap-request.json" => {
                    encode_enrollment_request(&decode_enrollment_request(b)?)
                }
                "bootstrap-response.json" => {
                    encode_enrollment_response(&decode_enrollment_response(b)?)
                }
                "bundle.json" => encode_bundle(&decode_bundle(b)?),
                _ => panic!("unknown vector"),
            }
        }
    }

    /// Codec boundaries and shared vectors, including secret cleanup on failure.
    #[cfg(test)]
    mod tests {
        use super::*;
        use sha2::{Digest, Sha256};
        // Shared public vectors from the Go wire package. No private certificate key.
        const PUBLICATION: &str = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/publication.json"
        ));
        const BUNDLE: &str =
            include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/bundle.json"));

        /// NIC GIDs round-trip only with exact lowercase hexadecimal spelling.
        #[test]
        fn gid_hex_round_trip_preserves_bytes_and_rejects_noncanonical_input() {
            let gid = std::array::from_fn(|i| (i as u8) * 17);
            let nic = RailMapping {
                device: "mlx5_0".into(),
                port: 1,
                rail: RailId(0),
                gid: Some(gid),
                numa_node: None,
            };
            let dto = nics_to_dto(std::slice::from_ref(&nic)).unwrap();
            assert_eq!(
                dto[0].gid.as_deref(),
                Some("00112233445566778899aabbccddeeff")
            );
            assert_eq!(nics_from_dto(dto).unwrap(), vec![nic.clone()]);
            let mut absent = nic.clone();
            absent.gid = None;
            assert_eq!(
                nics_from_dto(nics_to_dto(std::slice::from_ref(&absent)).unwrap()).unwrap(),
                vec![absent]
            );
            for value in [
                "".to_owned(),
                "0".repeat(31),
                "0".repeat(33),
                "AB".repeat(16),
                format!("{}g0", "00".repeat(15)),
                format!("{} 0", "00".repeat(15)),
                format!("{}é", "00".repeat(15)),
            ] {
                let mut dto = nics_to_dto(std::slice::from_ref(&nic)).unwrap();
                dto[0].gid = Some(value);
                assert_eq!(nics_from_dto(dto), Err(Error::InvalidRequest));
            }
        }

        /// One raw key record for hand-built key tables.
        fn record(generation: u64, suffix: u32, fill: u8, flags: u8) -> Vec<u8> {
            let mut r = KeyId::from_generation(generation, suffix)
                .unwrap()
                .0
                .to_vec();
            r.extend_from_slice(&[fill; 32]);
            r.push(flags);
            r
        }

        /// One raw cache group for hand-built key tables.
        fn group(cache: u8, records: &[Vec<u8>]) -> Vec<u8> {
            let mut g = vec![cache; 16];
            g.push(records.len() as u8);
            for r in records {
                g.extend_from_slice(r);
            }
            g
        }

        /// The fixture bundle with its key table replaced, without validation.
        fn with_table(generation: &str, table: &[u8]) -> Vec<u8> {
            let mut bundle: Value = serde_json::from_str(BUNDLE).unwrap();
            bundle["generation"] = generation.into();
            bundle["cache_keys"] = STANDARD.encode(table).into();
            serde_json::to_vec(&bundle).unwrap()
        }

        /// Key syntax and future epochs preserve invalid-request classification.
        #[test]
        fn bundle_key_generation_maps_syntax_and_future_epochs_to_invalid_request() {
            let ok = group(0x44, &[record(1, 0, 1, 1), record(1, 0, 2, 5)]);
            assert!(decode_bundle(&with_table("1", &ok)).is_ok());
            for id in [
                [1; 16],
                *b"RKG1\0\0\0\0\0\0\0\0\0\0\0\0",
                KeyId::from_generation(2, 0).unwrap().0,
            ] {
                let mut bad = ok.clone();
                bad[17..33].copy_from_slice(&id);
                assert_eq!(
                    decode_bundle(&with_table("1", &bad)).err(),
                    Some(Error::InvalidRequest)
                );
            }
        }

        /// The key table must be canonical padded base64.
        #[test]
        fn key_table_requires_canonical_base64() {
            let ok = group(0x44, &[record(1, 0, 1, 1), record(1, 0, 2, 5)]);
            let canonical = STANDARD.encode(&ok);
            assert!(decode_cache_keys_base64(&canonical, 1).is_ok());
            for malformed in [
                canonical.trim_end_matches('=').to_owned(),
                format!("{canonical}="),
                format!("{canonical}\n"),
                canonical.replace('=', " "),
                String::new() + "!" + &canonical[1..],
            ] {
                assert_eq!(
                    decode_cache_keys_base64(&malformed, 1).err(),
                    Some(Error::InvalidRequest)
                );
            }
        }

        /// Missing or invalid later fields must drop the already-owned secret field.
        #[test]
        fn encoded_material_is_owned_before_bundle_construction_completes() {
            let mut bundle: Value = serde_json::from_str(BUNDLE).unwrap();
            bundle.as_object_mut().unwrap().remove("schema_version");
            MATERIAL_DROPS.with(|drops| drops.set(0));
            assert!(Bundle::deserialize(&bundle).is_err());
            assert_eq!(MATERIAL_DROPS.with(|drops| drops.get()), 1);
            let bundle: Value = serde_json::from_str(BUNDLE).unwrap();
            MATERIAL_DROPS.with(|drops| drops.set(0));
            let decoded = Bundle::deserialize(&bundle).unwrap();
            assert_eq!(MATERIAL_DROPS.with(|drops| drops.get()), 0);
            drop(decoded);
            assert_eq!(MATERIAL_DROPS.with(|drops| drops.get()), 1);
        }

        /// Public bundle decoding preserves error classification after secret parsing.
        #[test]
        fn bundle_rejects_late_errors_after_material() {
            for (old, new) in [
                (
                    r#""generation":"18446744073709551615""#,
                    r#""generation":"01""#,
                ),
                (r#""schema_version":4,"#, ""),
            ] {
                let malformed = BUNDLE.replacen(old, new, 1);
                assert_ne!(malformed, BUNDLE);
                MATERIAL_DROPS.with(|drops| drops.set(0));
                assert!(matches!(
                    decode_bundle(malformed.as_bytes()),
                    Err(Error::InvalidRequest | Error::IncompatibleMembership)
                ));
                assert!(MATERIAL_DROPS.with(|drops| drops.get()) > 0);
            }
        }

        /// Decrypt keys are page-only and bounded; tables must be canonical.
        #[test]
        fn key_table_rules() {
            let page_active = record(2, 0, 1, 1);
            let origin_active = record(1, 0, 2, 5);
            let base = |extra: &[Vec<u8>]| {
                let mut records = vec![page_active.clone()];
                records.extend_from_slice(extra);
                records.push(origin_active.clone());
                records
            };
            // Decrypt and prepared page keys, sorted by ID.
            let good = group(0x44, &base(&[record(2, 1, 3, 2), record(2, 2, 4, 0)]));
            let keys = decode_cache_keys(&good, 2).unwrap();
            assert_eq!(keys[1].state, CacheKeyState::Decrypt);
            assert_eq!(keys[2].state, CacheKeyState::Prepared);
            assert_eq!(*encode_cache_keys(&keys).unwrap(), good);
            // Maximum decrypt keys.
            let decrypt: Vec<_> = (1..MAX_RETAINED_PAGE_KEYS as u32)
                .map(|i| record(2, i, 3, 2))
                .collect();
            assert!(decode_cache_keys(&group(0x44, &base(&decrypt)), 2).is_ok());
            let mut over = decrypt.clone();
            over.push(record(2, MAX_RETAINED_PAGE_KEYS as u32, 3, 2));
            for bad in [
                group(0x44, &base(&over)),
                // Two active page keys.
                group(0x44, &base(&[record(2, 1, 3, 1)])),
                // Two prepared page keys.
                group(0x44, &base(&[record(2, 1, 3, 0), record(2, 2, 3, 0)])),
                // Origin decrypt key.
                group(
                    0x44,
                    &[
                        page_active.clone(),
                        origin_active.clone(),
                        record(1, 1, 3, 6),
                    ],
                ),
                // Unknown state and unknown flag bits.
                group(0x44, &base(&[record(2, 1, 3, 3)])),
                group(0x44, &base(&[record(2, 1, 3, 0x8)])),
                // No active origin key.
                group(0x44, &[page_active.clone(), record(1, 0, 2, 4)]),
                // Unsorted keys.
                group(
                    0x44,
                    &[
                        record(2, 1, 3, 2),
                        page_active.clone(),
                        origin_active.clone(),
                    ],
                ),
                // Empty group, duplicate or unsorted groups, truncation.
                group(0x44, &[]),
                [group(0x44, &base(&[])), group(0x44, &base(&[]))].concat(),
                [group(0x45, &base(&[])), group(0x44, &base(&[]))].concat(),
                group(0x44, &base(&[]))[..60].to_vec(),
            ] {
                assert_eq!(
                    decode_cache_keys(&bad, 2).err(),
                    Some(Error::InvalidRequest)
                );
            }
        }

        /// The Go delta fixture applies exactly once and binds changed member content.
        #[test]
        fn go_delta_vector_applies_exactly_and_rejects_tampering() {
            let base = decode_publication(br#"{"schema_version":3,"cluster":"11111111-1111-4111-8111-111111111111","sequence":"1","membership_version":"1","members":[{"node":"22222222-2222-4222-8222-222222222222","shares":4,"peer_endpoint":"127.0.0.1:7443","rdma_nics":[],"site":""},{"node":"33333333-3333-4333-8333-333333333333","shares":4,"peer_endpoint":"127.0.0.2:7443","rdma_nics":[],"site":""}],"caches":[],"pools":[]}"#).unwrap();
            let delta = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/delta.json"));
            let next = apply_delta(&base, delta.as_bytes()).unwrap();
            assert_eq!(next.sequence.0, 2);
            assert_eq!(next.members.len(), 2);
            assert_eq!(next.members[0].shares.get(), 9);
            assert_eq!(next.members[1].shares.get(), 7);
            assert_eq!(
                format!("{:x}", Sha256::digest(canonical_content(&next).unwrap().0)),
                "39ebb5276013e97b7fa58322f1f65a72079c6634005010e61d435ec5ee46237b"
            );
            assert!(apply_delta(&next, delta.as_bytes()).is_err());
            assert!(
                apply_delta(
                    &base,
                    delta.replace("\"shares\":9", "\"shares\":8").as_bytes()
                )
                .is_err()
            );
        }

        /// Reject syntax aliases, duplicates, extra fields, and byte-limit violations.
        #[test]
        fn strict_numbers_duplicates_unknowns_and_bounds() {
            for (old, new) in [
                (
                    "\"schema_version\":3",
                    "\"schema_version\":3,\"schema_versi\\u006fn\":1",
                ),
                (
                    "\"schema_version\":3",
                    "\"schema_version\":3,\"future\":{\"x\":1,\"x\":2}",
                ),
                ("\"schema_version\":3", "\"schema_version\":2"),
                ("\"schema_version\":3", "\"schema_version\":4"),
                ("\"rail\":0", "\"rail\":-0"),
                ("\"shares\":4,", "\"shares\":4.0,"),
                ("\"numa_node\":4294967295", "\"numa_node\":null"),
                ("fabric-a", "\\ud800"),
                ("18446744073709551615", "01"),
                ("192.0.2.1:7443", "host:443"),
                ("[2001:db8::1]:7443", "[fe80::1%eth0]:443"),
                (
                    "/run/racer/cache-a/client/socket",
                    "/run/racer/cache-a//client/socket",
                ),
            ] {
                assert!(
                    decode_publication(PUBLICATION.replacen(old, new, 1).as_bytes()).is_err(),
                    "{new}"
                );
            }
            assert!(
                decode_publication(
                    PUBLICATION
                        .replacen(
                            "\"schema_version\":3",
                            "\"schema_version\":3,\"SCHEMA_VERSION\":42",
                            1
                        )
                        .as_bytes()
                )
                .is_err()
            );
            let nested = format!("{}{}", "[".repeat(65), "]".repeat(65));
            assert!(decode_enrollment_request(nested.as_bytes()).is_err());
        }
    }
}
