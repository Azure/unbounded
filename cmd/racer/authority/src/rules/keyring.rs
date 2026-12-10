//! Durable keyring: cache keys, their rotation, and the cluster CA.
//!
//! Each cache has one active page key and one active origin credentials key.
//! A rotation first adds prepared keys, then activates them after
//! `prepare_for`. On activation the old active page key becomes a `decrypt`
//! key, so pages sealed under it stay readable; a cache keeps at most
//! [`Policy::retained_page_keys`]` - 1` decrypt keys and drops the oldest.
//! Pruning happens only on activation: a pass that activates nothing never
//! drops a decrypt key, so lowering the setting (for example a rollout or a
//! failover to a primary with another value) takes effect at the next
//! rotation instead of dropping keys pages may still be sealed under.
//! Old origin credentials keys are dropped on activation. Caches are never
//! evicted to make room. Every change gets a new bundle generation; exhausted
//! generations fail.
//!
//! The first pass creates one cluster CA, an Ed25519 key and a self-signed
//! certificate valid for [`CA_LIFETIME`], and stores both here. Every seat
//! signs its serving certificate and node certificates with it, and the
//! bundle carries its certificate as the only peer trust root. It is never
//! rotated: a new CA needs a new `racer-state` Secret.

use crate::entropy::Entropy;
use base64::{Engine, engine::general_purpose::STANDARD};
use racer_wire::control::{
    self as wire, BundleGeneration, CacheDefinition, CacheEncryptionKey, CacheId, CacheKeyPurpose,
    CacheKeyRef, CacheKeyState, ClusterId, KeyId, KeyringBundle,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

/// Largest CA certificate DER accepted, and reserved in catalog capacity.
pub const MAX_CA_DER_BYTES: usize = wire::MAX_ROOT_DER_BYTES;

/// Lifetime of the cluster CA.
pub const CA_LIFETIME: Duration = Duration::from_secs(10 * 365 * 86400);

/// Readable page keys per cache (active plus decrypt) by default.
pub const DEFAULT_RETAINED_PAGE_KEYS: usize = 7;

/// Upper bound of the bundle envelope without roots and keys.
const ENVELOPE: usize = 512;

/// Bytes reserved in the state record for everything but keys and the CA
/// certificate: the record fields and the CA key.
const STATE_RESERVE: usize = 64 * 1024;

/// Clock skew allowance.
pub const SKEW: Duration = Duration::from_secs(60);

/// Keyring failures.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KeyringError {
    Invalid,
    /// Generations are exhausted.
    Unavailable,
    /// Admitted caches exceed capacity. Nothing is evicted.
    TooLarge,
    Entropy,
}

/// Cache keys stored in the state record, in canonical order (cache, purpose,
/// key ID). Serialized as the wire bundle's compact key table in base64, so
/// durable and wire key IDs share one encoding. Debug output omits material.
#[derive(Clone, Default, Eq, PartialEq)]
pub struct Keys(pub Vec<CacheEncryptionKey>);

impl std::ops::Deref for Keys {
    type Target = Vec<CacheEncryptionKey>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for Keys {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl std::fmt::Debug for Keys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries(self.0.iter().map(|k| {
                format!(
                    "Key({}/{:?}/{}/{:?})",
                    k.key.cache.0,
                    k.key.purpose,
                    hex(&k.key.id.0),
                    k.state
                )
            }))
            .finish()
    }
}

impl Serialize for Keys {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let encoded = wire::encode_cache_keys_base64(&self.0)
            .map_err(|_| serde::ser::Error::custom("invalid cache keys"))?;
        serializer.serialize_str(&encoded)
    }
}

impl<'de> Deserialize<'de> for Keys {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let encoded = zeroize::Zeroizing::new(String::deserialize(deserializer)?);
        // Generations are checked by `Durable::validate`.
        wire::decode_cache_keys_base64(&encoded, u64::MAX)
            .map(Keys)
            .map_err(|_| serde::de::Error::custom("invalid cache keys"))
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

/// The cluster CA: certificate and private key, both base64. Debug output
/// omits the key, and the key is wiped on drop.
#[derive(Clone, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClusterCa {
    /// Base64 DER of the self-signed CA certificate.
    pub certificate: String,
    /// Base64 PKCS#8 of the Ed25519 CA key.
    pub key: Secret,
}

impl std::fmt::Debug for ClusterCa {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClusterCa")
            .field("certificate", &self.certificate)
            .finish_non_exhaustive()
    }
}

impl ClusterCa {
    /// DER of the certificate.
    pub fn certificate_der(&self) -> Result<Vec<u8>, KeyringError> {
        STANDARD
            .decode(&self.certificate)
            .map_err(|_| KeyringError::Invalid)
    }

    /// PKCS#8 DER of the key.
    pub fn key_der(&self) -> Result<zeroize::Zeroizing<Vec<u8>>, KeyringError> {
        STANDARD
            .decode(self.key.0.as_bytes())
            .map(zeroize::Zeroizing::new)
            .map_err(|_| KeyringError::Invalid)
    }

    /// Check the pair: a self-signed Ed25519 CA certificate of at most
    /// [`MAX_CA_DER_BYTES`] and the key it certifies.
    pub fn validate(&self) -> Result<(), KeyringError> {
        let der = self.certificate_der()?;
        if der.is_empty() || der.len() > MAX_CA_DER_BYTES {
            return Err(KeyringError::Invalid);
        }
        let (rest, cert) =
            x509_parser::parse_x509_certificate(&der).map_err(|_| KeyringError::Invalid)?;
        if !rest.is_empty()
            || !cert.is_ca()
            || cert.public_key().algorithm.algorithm.to_id_string() != "1.3.101.112"
            || cert.verify_signature(None).is_err()
        {
            return Err(KeyringError::Invalid);
        }
        let key = rcgen::KeyPair::from_pkcs8_der_and_sign_algo(
            &rustls::pki_types::PrivatePkcs8KeyDer::from(self.key_der()?.as_slice()),
            &rcgen::PKCS_ED25519,
        )
        .map_err(|_| KeyringError::Invalid)?;
        if key.public_key_raw() != cert.public_key().subject_public_key.data.as_ref() {
            return Err(KeyringError::Invalid);
        }
        Ok(())
    }
}

/// Base64 secret text, wiped on drop.
#[derive(Clone, Default, Eq, PartialEq)]
pub struct Secret(pub zeroize::Zeroizing<String>);

impl Serialize for Secret {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Secret {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self(zeroize::Zeroizing::new(String::deserialize(
            deserializer,
        )?)))
    }
}

/// PKCS#8 v1 prefix of an Ed25519 private key (RFC 8410), followed by the
/// 32-byte seed.
const ED25519_PKCS8_PREFIX: [u8; 16] = [
    0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20,
];

/// Create a cluster CA from `rng`, valid from `now - SKEW` for
/// [`CA_LIFETIME`]. Ed25519 signing is deterministic, so the same entropy
/// and time give the same certificate.
pub fn new_ca(rng: &mut dyn Entropy, now: u64) -> Result<ClusterCa, KeyringError> {
    let mut pkcs8 = zeroize::Zeroizing::new(ED25519_PKCS8_PREFIX.to_vec());
    let mut seed = zeroize::Zeroizing::new([0u8; 32]);
    rng.fill(&mut *seed).map_err(|_| KeyringError::Entropy)?;
    pkcs8.extend_from_slice(&*seed);
    let key = rcgen::KeyPair::from_pkcs8_der_and_sign_algo(
        &rustls::pki_types::PrivatePkcs8KeyDer::from(pkcs8.as_slice()),
        &rcgen::PKCS_ED25519,
    )
    .map_err(|_| KeyringError::Invalid)?;
    let mut serial = [0u8; 16];
    rng.fill(&mut serial).map_err(|_| KeyringError::Entropy)?;
    serial[0] &= 0x7f;
    serial[0] |= 0x01;
    let mut p =
        rcgen::CertificateParams::new(Vec::<String>::new()).map_err(|_| KeyringError::Invalid)?;
    p.distinguished_name
        .push(rcgen::DnType::CommonName, "Racer cluster CA");
    p.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Constrained(0));
    p.key_usages = vec![
        rcgen::KeyUsagePurpose::KeyCertSign,
        rcgen::KeyUsagePurpose::CrlSign,
    ];
    p.serial_number = Some(rcgen::SerialNumber::from_slice(&serial));
    let at = |secs: u64| std::time::UNIX_EPOCH + Duration::from_secs(secs);
    p.not_before = at(now.saturating_sub(SKEW.as_secs())).into();
    p.not_after = at(now + CA_LIFETIME.as_secs()).into();
    let cert = p.self_signed(&key).map_err(|_| KeyringError::Invalid)?;
    Ok(ClusterCa {
        certificate: STANDARD.encode(cert.der()),
        key: Secret(zeroize::Zeroizing::new(STANDARD.encode(pkcs8.as_slice()))),
    })
}

/// Keyring stored in the state record.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Durable {
    pub generation: u64,
    pub keys: Keys,
    /// Unix seconds of the next preparation.
    pub next_rotation: u64,
    /// Unix seconds to activate prepared keys, or 0.
    pub activate_at: u64,
    /// Created by the first pass and never changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca: Option<ClusterCa>,
}

/// Rotation timing and retention. An authority setting.
#[derive(Clone, Copy, Debug)]
pub struct Policy {
    pub interval: Duration,
    pub prepare_for: Duration,
    /// Readable page keys per cache: the active key plus up to this many
    /// minus one decrypt keys. In `1..=`[`wire::MAX_RETAINED_PAGE_KEYS`].
    pub retained_page_keys: usize,
}

impl Policy {
    /// `retained_page_keys` clamped to its valid range.
    pub fn retained(&self) -> usize {
        self.retained_page_keys
            .clamp(1, wire::MAX_RETAINED_PAGE_KEYS)
    }
}

impl From<crate::config::Rotation> for Policy {
    fn from(r: crate::config::Rotation) -> Self {
        Self {
            interval: r.interval,
            prepare_for: r.prepare_for,
            retained_page_keys: r.retained_page_keys,
        }
    }
}

/// SHA-256 hex.
pub fn sha256(b: &[u8]) -> String {
    format!("{:x}", Sha256::digest(b))
}

const PURPOSES: [CacheKeyPurpose; 2] = [CacheKeyPurpose::Page, CacheKeyPurpose::OriginCredentials];

fn purpose_rank(p: CacheKeyPurpose) -> u8 {
    match p {
        CacheKeyPurpose::Page => 0,
        CacheKeyPurpose::OriginCredentials => 1,
    }
}

/// Canonical key order, matching the compact key table.
fn sort_keys(keys: &mut [CacheEncryptionKey]) {
    keys.sort_by(|a, b| {
        (&a.key.cache, purpose_rank(a.key.purpose), a.key.id.0).cmp(&(
            &b.key.cache,
            purpose_rank(b.key.purpose),
            b.key.id.0,
        ))
    });
}

impl Durable {
    /// Structural validation of a decoded keyring.
    pub fn validate(&self) -> Result<(), KeyringError> {
        wire::validate_cache_keys(&self.keys, self.generation)
            .map_err(|_| KeyringError::Invalid)?;
        if let Some(ca) = &self.ca {
            ca.validate()?;
        }
        Ok(())
    }

    /// DER of the CA certificate, the only peer trust root. Empty before
    /// the CA exists.
    pub fn root_ders(&self) -> Vec<Vec<u8>> {
        self.ca
            .iter()
            .filter_map(|ca| ca.certificate_der().ok())
            .collect()
    }

    /// Readable page keys (active plus decrypt) of the cache holding the
    /// most. Retention only shrinks on activation, so this can exceed the
    /// configured retention until the next rotation.
    pub fn readable_page_keys(&self) -> usize {
        let mut n: BTreeMap<&str, usize> = BTreeMap::new();
        for k in self.keys.iter().filter(|k| {
            k.key.purpose == CacheKeyPurpose::Page
                && matches!(k.state, CacheKeyState::Active | CacheKeyState::Decrypt)
        }) {
            *n.entry(k.key.cache.0.as_str()).or_default() += 1;
        }
        n.into_values().max().unwrap_or(0)
    }

    /// Caches with both active keys. This is the durable admission record.
    pub fn keyed_caches(&self) -> BTreeMap<String, bool> {
        let mut n: BTreeMap<String, usize> = BTreeMap::new();
        for k in self
            .keys
            .iter()
            .filter(|k| k.state == CacheKeyState::Active)
        {
            *n.entry(k.key.cache.0.clone()).or_default() += 1;
        }
        n.into_iter().map(|(k, v)| (k, v == 2)).collect()
    }

    /// Wire bundle for clients. Needs the CA.
    pub fn bundle(&self, cluster: &str) -> Result<KeyringBundle, KeyringError> {
        let b = KeyringBundle {
            schema_version: wire::KEYRING_SCHEMA_VERSION,
            cluster: ClusterId(cluster.into()),
            generation: BundleGeneration(self.generation),
            peer_trust_roots: self.root_ders(),
            cache_keys: self.keys.0.clone(),
        };
        wire::encode_bundle(&b).map_err(|_| KeyringError::Invalid)?;
        Ok(b)
    }
}

/// Keys one cache holds at most with `retained` readable page keys: those,
/// one prepared page key, and an active and a prepared origin key.
pub fn keys_per_cache(retained: usize) -> usize {
    retained.clamp(1, wire::MAX_RETAINED_PAGE_KEYS) + 3
}

/// Number of caches that always fit, with every cache holding
/// [`keys_per_cache`] keys and a CA certificate of [`MAX_CA_DER_BYTES`],
/// under both the bundle byte limit and the state record limit. Computed
/// from the compact key table encoding.
pub fn catalog_capacity(retained: usize) -> usize {
    let per_cache =
        wire::KEY_GROUP_HEADER_BYTES + keys_per_cache(retained) * wire::KEY_RECORD_BYTES;
    // Base64 plus the JSON quotes and comma.
    let ca_cost = MAX_CA_DER_BYTES.div_ceil(3) * 4 + 3;
    let bundle = (wire::MAX_BUNDLE_BYTES - ENVELOPE - ca_cost) / 4 * 3;
    let state = (super::state::MAX_BYTES - STATE_RESERVE - ca_cost) / 4 * 3;
    bundle.min(state) / per_cache
}

/// Keep keyed caches, then fill free slots in UID order. Never evicts.
pub fn admit_catalog(
    catalog: &[CacheDefinition],
    durable: &Durable,
    retained: usize,
) -> Result<Vec<CacheDefinition>, KeyringError> {
    let capacity = catalog_capacity(retained);
    let keyed = durable.keyed_caches();
    let existing = catalog
        .iter()
        .filter(|c| keyed.get(&c.id.0) == Some(&true))
        .count();
    if existing > capacity {
        return Err(KeyringError::TooLarge);
    }
    let mut free = capacity - existing;
    let mut out = Vec::new();
    for c in catalog {
        if keyed.get(&c.id.0) == Some(&true) {
            out.push(c.clone());
        } else if free > 0 {
            free -= 1;
            out.push(c.clone());
        }
    }
    Ok(out)
}

fn new_key(
    rng: &mut dyn Entropy,
    cache: &str,
    purpose: CacheKeyPurpose,
    state: CacheKeyState,
    generation: u64,
) -> Result<CacheEncryptionKey, KeyringError> {
    let mut suffix = [0u8; 4];
    rng.fill(&mut suffix).map_err(|_| KeyringError::Entropy)?;
    let id = KeyId::from_generation(generation, u32::from_be_bytes(suffix))
        .map_err(|_| KeyringError::Unavailable)?;
    let mut material = zeroize::Zeroizing::new([0u8; 32]);
    rng.fill(&mut *material)
        .map_err(|_| KeyringError::Entropy)?;
    Ok(CacheEncryptionKey::new(
        CacheKeyRef {
            cache: CacheId(cache.into()),
            id,
            purpose,
        },
        state,
        material,
    ))
}

/// Keep the newest `retained - 1` decrypt page keys of each cache.
fn prune_decrypt(keys: &mut Vec<CacheEncryptionKey>, retained: usize) {
    let keep = retained.clamp(1, wire::MAX_RETAINED_PAGE_KEYS) - 1;
    let mut by_cache: BTreeMap<String, Vec<(u64, [u8; 16])>> = BTreeMap::new();
    for k in keys.iter().filter(|k| k.state == CacheKeyState::Decrypt) {
        by_cache
            .entry(k.key.cache.0.clone())
            .or_default()
            .push((k.key.id.generation().unwrap_or(0), k.key.id.0));
    }
    let mut drop = BTreeSet::new();
    for (cache, mut ids) in by_cache {
        // Newest first.
        ids.sort_unstable_by(|a, b| b.cmp(a));
        for (_, id) in ids.into_iter().skip(keep) {
            drop.insert((cache.clone(), id));
        }
    }
    if !drop.is_empty() {
        keys.retain(|k| {
            k.state != CacheKeyState::Decrypt
                || !drop.contains(&(k.key.cache.0.clone(), k.key.id.0))
        });
    }
}

/// Plan output.
pub struct Plan {
    pub durable: Durable,
    pub changed: bool,
}

/// Compute the next keyring. `catalog` must already be admitted.
#[cfg(test)]
pub fn plan(
    policy: &Policy,
    current: &Durable,
    catalog: &[CacheDefinition],
    now: u64,
) -> Result<Plan, KeyringError> {
    plan_with(
        policy,
        current,
        Some(catalog),
        now,
        &mut crate::entropy::OsEntropy,
    )
}

/// Like [`plan`], but `None` means the catalog is unknown, for example before
/// the ClusterCache watch synced or when it failed to build. Cache keys are
/// then neither added nor removed: an unknown catalog is not an empty one,
/// and dropping keys would give existing caches new keys later. The CA is
/// created either way.
pub fn plan_with(
    policy: &Policy,
    current: &Durable,
    catalog: Option<&[CacheDefinition]>,
    now: u64,
    rng: &mut dyn Entropy,
) -> Result<Plan, KeyringError> {
    let mut d = current.clone();
    // A key created now belongs to the next generation.
    let next = current.generation.checked_add(1);
    let creation = next.unwrap_or(0);

    // Remove keys of deleted caches.
    if let Some(catalog) = catalog {
        let wanted: BTreeSet<&str> = catalog.iter().map(|c| c.id.0.as_str()).collect();
        d.keys.retain(|k| wanted.contains(k.key.cache.0.as_str()));
    }

    // Add missing keys.
    for c in catalog.unwrap_or_default() {
        for p in PURPOSES {
            if !d
                .keys
                .iter()
                .any(|k| k.key.cache.0 == c.id.0 && k.key.purpose == p)
            {
                if creation == 0 {
                    return Err(KeyringError::Unavailable);
                }
                d.keys
                    .push(new_key(rng, &c.id.0, p, CacheKeyState::Active, creation)?);
            }
        }
    }

    if d.next_rotation == 0 {
        d.next_rotation = now + (policy.interval - policy.prepare_for).as_secs();
    }
    if d.activate_at != 0 && now >= d.activate_at {
        let prepared: BTreeSet<(String, u8)> = d
            .keys
            .iter()
            .filter(|k| k.state == CacheKeyState::Prepared)
            .map(|k| (k.key.cache.0.clone(), purpose_rank(k.key.purpose)))
            .collect();
        let replaced = |k: &CacheEncryptionKey| {
            k.state == CacheKeyState::Active
                && prepared.contains(&(k.key.cache.0.clone(), purpose_rank(k.key.purpose)))
        };
        // Old origin keys go; old page keys stay readable.
        d.keys
            .retain(|k| !(replaced(k) && k.key.purpose == CacheKeyPurpose::OriginCredentials));
        for k in d.keys.iter_mut() {
            if replaced(k) {
                k.state = CacheKeyState::Decrypt;
            }
        }
        for k in d.keys.iter_mut() {
            if k.state == CacheKeyState::Prepared {
                k.state = CacheKeyState::Active;
            }
        }
        d.activate_at = 0;
        d.next_rotation = now + (policy.interval - policy.prepare_for).as_secs();
        prune_decrypt(&mut d.keys, policy.retained());
    } else if d.activate_at == 0 && now >= d.next_rotation && !d.keys.is_empty() {
        if creation == 0 {
            return Err(KeyringError::Unavailable);
        }
        let mut prepared = Vec::new();
        for k in d.keys.iter().filter(|k| k.state == CacheKeyState::Active) {
            prepared.push(new_key(
                rng,
                &k.key.cache.0,
                k.key.purpose,
                CacheKeyState::Prepared,
                creation,
            )?);
        }
        d.keys.extend(prepared);
        d.activate_at = now + policy.prepare_for.as_secs();
    }
    sort_keys(&mut d.keys);

    if d.ca.is_none() {
        d.ca = Some(new_ca(rng, now)?);
    }

    let changed = current.keys != d.keys
        || current.ca != d.ca
        || current.activate_at != d.activate_at
        || current.next_rotation != d.next_rotation;
    if current.keys != d.keys || current.ca != d.ca {
        d.generation = next.ok_or(KeyringError::Unavailable)?;
    }
    Ok(Plan {
        durable: d,
        changed,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::entropy::{Failing, OsEntropy};
    use racer_core::rng::SplitMix64;

    const CLUSTER: &str = "11111111-1111-4111-8111-111111111111";
    const DAY: u64 = 86400;

    pub fn policy() -> Policy {
        Policy {
            interval: Duration::from_secs(DAY),
            prepare_for: Duration::from_secs(3600),
            retained_page_keys: DEFAULT_RETAINED_PAGE_KEYS,
        }
    }

    fn now() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    fn cache(n: u8) -> CacheDefinition {
        let id = format!("{n:08x}-1111-4111-8111-111111111111");
        let (client, origin) = wire::canonical_socket_paths(&format!("c{n}")).unwrap();
        CacheDefinition {
            id: CacheId(id),
            name: format!("c{n}"),
            client_socket: client,
            priority: wire::DEFAULT_PRIORITY,
            mode: wire::CacheMode::Cached,
            origin: None,
            origin_socket: origin,
        }
    }

    #[test]
    fn initial_keys_rotation_and_activation() {
        let t = now();
        let p = plan(&policy(), &Durable::default(), &[cache(1)], t).unwrap();
        assert!(p.changed);
        let d = p.durable;
        assert_eq!(d.generation, 1);
        assert_eq!(d.keys.len(), 2);
        d.validate().unwrap();
        assert_eq!(d.root_ders().len(), 1);
        d.ca.as_ref().unwrap().validate().unwrap();
        let b = d.bundle(CLUSTER).unwrap();
        assert_eq!(b.cache_keys.len(), 2);

        // Steady state: nothing changes.
        let p2 = plan(&policy(), &d, &[cache(1)], t + 10).unwrap();
        assert_eq!(p2.durable.generation, 1);
        assert_eq!(p2.durable.keys, d.keys);

        // Prepare.
        let t2 = d.next_rotation;
        let p3 = plan(&policy(), &p2.durable, &[cache(1)], t2).unwrap();
        assert_eq!(p3.durable.generation, 2);
        assert_eq!(p3.durable.keys.len(), 4);
        assert!(p3.durable.activate_at > 0);
        p3.durable.validate().unwrap();
        p3.durable.bundle(CLUSTER).unwrap();

        // Activate.
        let t3 = p3.durable.activate_at;
        let p4 = plan(&policy(), &p3.durable, &[cache(1)], t3).unwrap();
        assert_eq!(p4.durable.generation, 3);
        // New active page and origin keys, and the old page key kept for reads.
        assert_eq!(p4.durable.keys.len(), 3);
        p4.durable.validate().unwrap();
        let old: Vec<_> = d.keys.iter().map(|k| k.key.id).collect();
        for k in p4.durable.keys.iter() {
            if old.contains(&k.key.id) {
                assert_eq!(k.state, CacheKeyState::Decrypt);
                assert_eq!(k.key.purpose, CacheKeyPurpose::Page);
            } else {
                assert_eq!(k.state, CacheKeyState::Active);
            }
        }
        let b = p4.durable.bundle(CLUSTER).unwrap();
        let encoded = wire::encode_bundle(&b).unwrap();
        assert!(wire::decode_bundle(&encoded).unwrap().cache_keys == b.cache_keys);
    }

    #[test]
    fn deleted_cache_drops_keys_and_generation_exhaustion_fails() {
        let t = now();
        let d = plan(&policy(), &Durable::default(), &[cache(1), cache(2)], t)
            .unwrap()
            .durable;
        let d2 = plan(&policy(), &d, &[cache(2)], t).unwrap().durable;
        assert_eq!(d2.keys.len(), 2);
        assert_eq!(d2.generation, 2);
        let mut max = d2.clone();
        max.generation = u64::MAX;
        assert_eq!(
            plan(&policy(), &max, &[cache(2), cache(3)], t).err(),
            Some(KeyringError::Unavailable)
        );
        // No change at exhaustion is fine.
        assert!(!plan(&policy(), &max, &[cache(2)], t).unwrap().changed);
    }

    #[test]
    fn unknown_catalog_keeps_cache_keys() {
        // A new primary whose ClusterCache watch has not synced must not drop
        // keys, or existing caches would silently get new keys later.
        let t = now();
        let d = plan(&policy(), &Durable::default(), &[cache(1), cache(2)], t)
            .unwrap()
            .durable;
        let p = plan_with(&policy(), &d, None, t, &mut OsEntropy).unwrap();
        assert_eq!(p.durable.keys, d.keys);
        assert_eq!(p.durable.generation, d.generation);
        assert!(!p.changed);
        // Rotation still proceeds on the existing keys.
        let p = plan_with(&policy(), &d, None, d.next_rotation, &mut OsEntropy).unwrap();
        assert_eq!(p.durable.keys.len(), 8);
        assert!(d.keys.iter().all(|k| p.durable.keys.contains(k)));
        // An empty known catalog does drop them.
        assert!(
            plan_with(&policy(), &d, Some(&[]), t, &mut OsEntropy)
                .unwrap()
                .durable
                .keys
                .is_empty()
        );
    }

    #[test]
    fn capacity_never_evicts() {
        let cap = catalog_capacity(DEFAULT_RETAINED_PAGE_KEYS);
        assert!(cap >= 900, "{cap}");
        assert!(catalog_capacity(1) > cap);
        let catalog: Vec<_> = (0..3).map(cache).collect();
        let mut d = Durable::default();
        assert_eq!(
            admit_catalog(&catalog, &d, DEFAULT_RETAINED_PAGE_KEYS)
                .unwrap()
                .len(),
            3
        );
        d.generation = 1;
        for c in &catalog {
            for p in PURPOSES {
                d.keys
                    .push(new_key(&mut OsEntropy, &c.id.0, p, CacheKeyState::Active, 1).unwrap());
            }
        }
        assert_eq!(d.keyed_caches().len(), 3);
    }

    /// At maximum catalog, with every cache holding all retained page keys
    /// and a prepared rotation, and the largest CA certificate, the bundle
    /// and the state record fit and decode.
    #[test]
    fn maximum_catalog_fits_bundle_and_state_record() {
        let retained = DEFAULT_RETAINED_PAGE_KEYS;
        let cap = catalog_capacity(retained);
        let t = now();
        let mut big = Durable {
            generation: 20,
            ..Default::default()
        };
        let mut rng = SplitMix64::new(1);
        for i in 0..cap {
            let id = format!("{i:08x}-2222-4222-8222-222222222222");
            for g in 0..retained as u64 {
                let state = if g == 0 {
                    CacheKeyState::Active
                } else {
                    CacheKeyState::Decrypt
                };
                big.keys
                    .push(new_key(&mut rng, &id, CacheKeyPurpose::Page, state, 10 - g).unwrap());
            }
            big.keys.push(
                new_key(
                    &mut rng,
                    &id,
                    CacheKeyPurpose::Page,
                    CacheKeyState::Prepared,
                    20,
                )
                .unwrap(),
            );
            big.keys.push(
                new_key(
                    &mut rng,
                    &id,
                    CacheKeyPurpose::OriginCredentials,
                    CacheKeyState::Active,
                    10,
                )
                .unwrap(),
            );
            big.keys.push(
                new_key(
                    &mut rng,
                    &id,
                    CacheKeyPurpose::OriginCredentials,
                    CacheKeyState::Prepared,
                    20,
                )
                .unwrap(),
            );
        }
        assert_eq!(big.keys.len(), cap * keys_per_cache(retained));
        sort_keys(&mut big.keys);
        big.ca = Some(new_ca(&mut rng, t).unwrap());
        big.validate().unwrap();
        // Account for a CA certificate of the largest accepted size.
        let real = big.ca.as_ref().unwrap().certificate.len();
        let padding = MAX_CA_DER_BYTES.div_ceil(3) * 4 - real;
        let b = big.bundle(CLUSTER).unwrap();
        let encoded = wire::encode_bundle(&b).unwrap();
        assert!(
            encoded.len() + padding <= wire::MAX_BUNDLE_BYTES,
            "{}",
            encoded.len()
        );
        let decoded = wire::decode_bundle(&encoded).unwrap();
        assert_eq!(decoded.cache_keys.len(), big.keys.len());
        let record = super::super::state::StateRecord {
            version: super::super::state::VERSION,
            cluster: CLUSTER.into(),
            term: super::super::state::Term {
                lease_uid: "l".into(),
                transitions: 1,
                holder: "h".into(),
            },
            writer_pod_uid: "p".into(),
            keyring: big.clone(),
            ..Default::default()
        };
        let state = super::super::state::encode(&record).unwrap();
        assert!(
            state.len() + padding < super::super::state::MAX_BYTES,
            "{}",
            state.len()
        );
        let back = super::super::state::decode(CLUSTER, true, Some(&state))
            .unwrap()
            .unwrap();
        assert_eq!(back.keyring, big);
    }

    /// Pages stay readable for N - 1 rotations: each activation turns the old
    /// page key into a decrypt key and drops the oldest beyond N - 1.
    #[test]
    fn rotation_retains_page_keys() {
        let t = now();
        let pol = Policy {
            retained_page_keys: 3,
            ..policy()
        };
        let mut d = plan(&pol, &Durable::default(), &[cache(1)], t)
            .unwrap()
            .durable;
        let first = d
            .keys
            .iter()
            .find(|k| k.key.purpose == CacheKeyPurpose::Page)
            .unwrap()
            .key
            .id;
        let readable = |d: &Durable, id: KeyId| d.keys.iter().any(|k| k.key.id == id);
        for rotation in 1..=3 {
            d = plan(&pol, &d, &[cache(1)], d.next_rotation)
                .unwrap()
                .durable;
            d = plan(&pol, &d, &[cache(1)], d.activate_at).unwrap().durable;
            d.validate().unwrap();
            let decrypt = d
                .keys
                .iter()
                .filter(|k| k.state == CacheKeyState::Decrypt)
                .count();
            assert_eq!(decrypt, rotation.min(2), "rotation {rotation}");
            assert_eq!(readable(&d, first), rotation < 3, "rotation {rotation}");
            assert_eq!(
                d.keys
                    .iter()
                    .filter(|k| k.key.purpose == CacheKeyPurpose::OriginCredentials)
                    .count(),
                1
            );
        }
        // Lowering N keeps every key until the next activation.
        let one = Policy {
            retained_page_keys: 1,
            ..policy()
        };
        let p = plan(&one, &d, &[cache(1)], d.next_rotation - 1).unwrap();
        assert!(!p.changed);
        assert_eq!(p.durable.keys, d.keys);
        assert_eq!(d.readable_page_keys(), 3);
        // Preparing does not prune either; activating does.
        let d = plan(&one, &d, &[cache(1)], d.next_rotation)
            .unwrap()
            .durable;
        assert_eq!(d.readable_page_keys(), 3);
        let p = plan(&one, &d, &[cache(1)], d.activate_at).unwrap();
        assert!(p.changed);
        assert_eq!(p.durable.readable_page_keys(), 1);
        assert!(
            p.durable
                .keys
                .iter()
                .all(|k| k.state == CacheKeyState::Active)
        );
    }

    /// Six readable page keys and a retention of two: passes without an
    /// activation keep all six; the next activation prunes to two.
    #[test]
    fn retention_shrinks_only_on_activation() {
        let wide = Policy {
            retained_page_keys: 6,
            ..policy()
        };
        let mut d = plan(&wide, &Durable::default(), &[cache(1)], now())
            .unwrap()
            .durable;
        for _ in 0..5 {
            d = plan(&wide, &d, &[cache(1)], d.next_rotation)
                .unwrap()
                .durable;
            d = plan(&wide, &d, &[cache(1)], d.activate_at).unwrap().durable;
        }
        assert_eq!(d.readable_page_keys(), 6);
        let two = Policy {
            retained_page_keys: 2,
            ..policy()
        };
        for t in [d.next_rotation - 2, d.next_rotation - 1] {
            let p = plan(&two, &d, &[cache(1)], t).unwrap();
            assert!(!p.changed);
            assert_eq!(p.durable.readable_page_keys(), 6);
        }
        let d = plan(&two, &d, &[cache(1)], d.next_rotation)
            .unwrap()
            .durable;
        assert_eq!(d.readable_page_keys(), 6);
        let d = plan(&two, &d, &[cache(1)], d.activate_at).unwrap().durable;
        d.validate().unwrap();
        assert_eq!(d.readable_page_keys(), 2);
    }

    #[test]
    fn validate_rejects_bad_state() {
        const C: &str = "11111111-1111-4111-8111-111111111111";
        let key = |state, generation| {
            new_key(&mut OsEntropy, C, CacheKeyPurpose::Page, state, generation).unwrap()
        };
        let mut d = Durable {
            generation: 1,
            ..Default::default()
        };
        d.keys.push(key(CacheKeyState::Active, 1));
        d.validate().unwrap();
        let mut two = d.clone();
        two.keys.push(key(CacheKeyState::Active, 1));
        assert!(two.validate().is_err());
        let mut future = d.clone();
        future.keys[0] = key(CacheKeyState::Active, 5);
        assert!(future.validate().is_err());
        let mut origin_decrypt = d.clone();
        origin_decrypt.keys.push(
            new_key(
                &mut OsEntropy,
                C,
                CacheKeyPurpose::OriginCredentials,
                CacheKeyState::Active,
                1,
            )
            .unwrap(),
        );
        origin_decrypt.keys.push(
            new_key(
                &mut OsEntropy,
                C,
                CacheKeyPurpose::OriginCredentials,
                CacheKeyState::Decrypt,
                1,
            )
            .unwrap(),
        );
        assert!(origin_decrypt.validate().is_err());
        // Debug never shows material, and the record round-trips.
        let debug = format!("{d:?}");
        assert!(debug.contains("Active") && !debug.contains("material"));
        let json = serde_json::to_string(&d).unwrap();
        assert_eq!(serde_json::from_str::<Durable>(&json).unwrap(), d);
    }

    #[test]
    fn cluster_ca_is_created_once_and_checked() {
        let t = now();
        let p = plan(&policy(), &Durable::default(), &[], t).unwrap();
        assert!(p.changed);
        let d = p.durable;
        assert_eq!(d.generation, 1);
        let ca = d.ca.clone().unwrap();
        ca.validate().unwrap();
        assert_eq!(d.root_ders(), vec![ca.certificate_der().unwrap()]);
        assert_eq!(d.bundle(CLUSTER).unwrap().peer_trust_roots, d.root_ders());
        // Later passes keep it and change nothing.
        let p = plan(&policy(), &d, &[], t + CA_LIFETIME.as_secs() / 2).unwrap();
        assert!(!p.changed);
        assert_eq!(p.durable.ca, d.ca);
        // Debug output never shows the key.
        assert!(!format!("{d:?}").contains(ca.key.0.as_str()));
        // A key that does not match the certificate is refused.
        let other = new_ca(&mut OsEntropy, t).unwrap();
        let mixed = ClusterCa {
            certificate: ca.certificate.clone(),
            key: other.key.clone(),
        };
        assert_eq!(mixed.validate(), Err(KeyringError::Invalid));
        let mut bad = d.clone();
        bad.ca = Some(mixed);
        assert!(bad.validate().is_err());
        // The same entropy and time give the same CA.
        assert_eq!(
            new_ca(&mut SplitMix64::new(3), t).unwrap(),
            new_ca(&mut SplitMix64::new(3), t).unwrap()
        );
        assert_eq!(new_ca(&mut Failing, t).err(), Some(KeyringError::Entropy));
    }

    #[test]
    fn plan_uses_injected_entropy() {
        let catalog: Vec<_> = (0..2).map(cache).collect();
        let d = Durable::default();
        let t = now();
        let a = plan_with(&policy(), &d, Some(&catalog), t, &mut SplitMix64::new(5)).unwrap();
        let b = plan_with(&policy(), &d, Some(&catalog), t, &mut SplitMix64::new(5)).unwrap();
        assert!(a.changed);
        assert_eq!(
            serde_json::to_vec(&a.durable).unwrap(),
            serde_json::to_vec(&b.durable).unwrap()
        );
        let c = plan_with(&policy(), &d, Some(&catalog), t, &mut SplitMix64::new(6)).unwrap();
        assert_ne!(
            serde_json::to_vec(&a.durable).unwrap(),
            serde_json::to_vec(&c.durable).unwrap()
        );
        assert_eq!(
            plan_with(&policy(), &d, Some(&catalog), t, &mut Failing).err(),
            Some(KeyringError::Entropy)
        );
    }
}
