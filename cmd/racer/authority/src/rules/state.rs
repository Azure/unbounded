//! Durable state record kept in the `racer-state` Secret, and writer fencing.
//!
//! A resourceVersion CAS only orders writes. It does not stop an old primary.
//! Every record names the primary term that wrote it: the primary Lease UID,
//! its `leaseTransitions` at claim time, and the holder identity, which has a
//! per-process nonce. A writer refuses to write over a newer term, and becomes
//! permanently fenced once it sees one.

use super::keyring::Durable;
use crate::limits;
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

/// Record schema version. Version 2 holds the cluster CA instead of seat
/// issuer roots. A record of an older version is discarded and the cluster
/// starts fresh, see [`decode`].
pub const VERSION: u32 = 2;

/// Largest encoded record, below the 1 MiB object limit.
pub const MAX_BYTES: usize = 900 * 1024;

/// Durable state failures. All of them fail closed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StateError {
    /// The record cannot be decoded or breaks an invariant.
    Invalid,
    /// The Secret was initialized before but its data is gone.
    Wiped,
    /// The record names another cluster.
    ClusterMismatch,
    /// The primary Lease was recreated. Its transitions restarted.
    LeaseReplaced,
    TooLarge,
    /// A newer term wrote the record. This writer must stop.
    StaleTerm,
    /// A counter would go backward.
    Rollback,
}

/// A primary term.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Term {
    pub lease_uid: String,
    pub transitions: u64,
    /// `<pod name>/<nonce>`.
    pub holder: String,
}

/// The JSON state record.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StateRecord {
    pub version: u32,
    /// Equals the Secret UID.
    pub cluster: String,
    pub term: Term,
    pub writer_pod_uid: String,
    pub sequence: u64,
    pub membership_version: u64,
    pub content_hash: String,
    pub membership_hash: String,
    pub publication_bytes: u64,
    pub desired_seats: u8,
    pub keyring: Durable,
    pub committed_at: u64,
    /// Page size of the committed publication, or 0 before the first one.
    /// Fixed at cluster creation: later primaries publish this value and
    /// ignore their own `RACER_PAGE_BYTES`, since running nodes refuse a
    /// publication that changes the page size.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub page_bytes: u64,
}

fn is_zero(v: &u64) -> bool {
    *v == 0
}

fn hex64(v: &str) -> bool {
    v.len() == 64
        && v.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Decode Secret data.
///
/// Empty data is a fresh install only when the Secret was never initialized.
/// Initialized Secrets without valid data fail closed.
///
/// A record written by an older release (a `version` below [`VERSION`]) is
/// also a fresh install: its keyring and trust material cannot be carried
/// over, and every Pod that could use them runs the older release, which
/// refuses this version's records. The next commit replaces it under the
/// current primary term. A newer version still fails closed.
pub fn decode(
    secret_uid: &str,
    initialized: bool,
    data: Option<&[u8]>,
) -> Result<Option<StateRecord>, StateError> {
    let data = data.unwrap_or_default();
    if data.is_empty() {
        return if initialized {
            Err(StateError::Wiped)
        } else {
            Ok(None)
        };
    }
    if data.len() > MAX_BYTES {
        return Err(StateError::TooLarge);
    }
    #[derive(Deserialize)]
    struct Versioned {
        version: u32,
    }
    let v: Versioned = serde_json::from_slice(data).map_err(|_| StateError::Invalid)?;
    if v.version < VERSION {
        return Ok(None);
    }
    let r: StateRecord = serde_json::from_slice(data).map_err(|_| StateError::Invalid)?;
    if r.version != VERSION {
        return Err(StateError::Invalid);
    }
    if r.cluster != secret_uid {
        return Err(StateError::ClusterMismatch);
    }
    if r.term.lease_uid.is_empty() || r.term.holder.is_empty() || r.writer_pod_uid.is_empty() {
        return Err(StateError::Invalid);
    }
    // Before the first publication counters are zero and hashes empty.
    let published = r.sequence != 0;
    if published != (r.membership_version != 0)
        || published != hex64(&r.content_hash)
        || published != hex64(&r.membership_hash)
        || (!published && (!r.content_hash.is_empty() || !r.membership_hash.is_empty()))
        || r.desired_seats as usize > crate::annotations::MAX_SEATS
        || (r.page_bytes != 0 && racer_wire::object::PageSize::from_wire(r.page_bytes).is_err())
    {
        return Err(StateError::Invalid);
    }
    r.keyring.validate().map_err(|_| StateError::Invalid)?;
    Ok(Some(r))
}

/// Encode a record for the Secret. The output holds key material and is
/// wiped on drop; it is written into a buffer reserved up front so no partial
/// copy is freed unwiped.
pub fn encode(r: &StateRecord) -> Result<Zeroizing<Vec<u8>>, StateError> {
    struct Bounded(Zeroizing<Vec<u8>>);
    impl std::io::Write for Bounded {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.len() > MAX_BYTES - self.0.len() {
                return Err(std::io::ErrorKind::FileTooLarge.into());
            }
            self.0.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut out = Bounded(Zeroizing::new(Vec::with_capacity(MAX_BYTES)));
    serde_json::to_writer(&mut out, r).map_err(|e| {
        if e.is_io() {
            StateError::TooLarge
        } else {
            StateError::Invalid
        }
    })?;
    Ok(out.0)
}

/// Check that `term` may write over `current`.
///
/// Transitions reset when the Lease is recreated, so term ordering only
/// holds within one Lease UID. A record stamped under another UID may be
/// taken over only when `live_lease_uid` (read from the API after the
/// record) is this term's UID: the stamped Lease is then gone, and its
/// holder can no longer renew. The rule is asymmetric: once the live term
/// stamps the record, the old holder reads a foreign UID while the live
/// UID is not its own, so it is fenced and cannot take the record back.
/// Counters stay monotonic because takeover stamps on top of `current`.
pub fn authorize_write(
    current: Option<&StateRecord>,
    term: &Term,
    live_lease_uid: Option<&str>,
) -> Result<(), StateError> {
    let Some(c) = current else { return Ok(()) };
    if c.term.lease_uid != term.lease_uid {
        if live_lease_uid == Some(term.lease_uid.as_str()) {
            return Ok(());
        }
        return Err(StateError::LeaseReplaced);
    }
    if c.term.transitions > term.transitions
        || (c.term.transitions == term.transitions && c.term.holder != term.holder)
    {
        return Err(StateError::StaleTerm);
    }
    Ok(())
}

/// Reject decreasing counters or a reused version with other content.
pub fn check_monotonic(prev: &StateRecord, next: &StateRecord) -> Result<(), StateError> {
    if next.sequence < prev.sequence
        || next.membership_version < prev.membership_version
        || next.keyring.generation < prev.keyring.generation
        || (next.sequence == prev.sequence && next.content_hash != prev.content_hash)
        || (next.membership_version == prev.membership_version
            && next.membership_hash != prev.membership_hash)
    {
        return Err(StateError::Rollback);
    }
    Ok(())
}

/// Tracks whether this process may still write.
#[derive(Debug)]
pub struct Writer {
    term: Term,
    fenced: bool,
}

impl Writer {
    pub fn new(term: Term) -> Self {
        Self {
            term,
            fenced: false,
        }
    }

    pub fn term(&self) -> &Term {
        &self.term
    }

    /// Feed every record read from the API. A newer term fences for good.
    /// `live_lease_uid` is the UID of the primary Lease read after `current`,
    /// if known; see [`authorize_write`] for the takeover rule.
    pub fn observe(
        &mut self,
        current: Option<&StateRecord>,
        live_lease_uid: Option<&str>,
    ) -> Result<(), StateError> {
        if self.fenced {
            return Err(StateError::StaleTerm);
        }
        if let Err(e) = authorize_write(current, &self.term, live_lease_uid) {
            self.fenced = true;
            return Err(e);
        }
        Ok(())
    }

    pub fn may_write(&self) -> bool {
        !self.fenced
    }

    /// Stamp this term on a copy of `current`, keeping counters.
    pub fn stamp(
        &self,
        base: StateRecord,
        cluster: &str,
        pod_uid: &str,
        now_unix: u64,
    ) -> StateRecord {
        StateRecord {
            version: VERSION,
            cluster: cluster.into(),
            term: self.term.clone(),
            writer_pod_uid: pod_uid.into(),
            committed_at: now_unix,
            ..base
        }
    }
}

/// Authority with a monotonic deadline. Every serve, issue, and write checks it.
#[derive(Clone, Copy, Debug)]
pub struct Freshness {
    until: Option<Instant>,
}

impl Freshness {
    pub const fn none() -> Self {
        Self { until: None }
    }

    /// Fresh until `confirmed + limit`.
    pub fn confirmed(confirmed: Instant, limit: Duration) -> Self {
        Self {
            until: Some(confirmed + limit),
        }
    }

    pub fn fresh(&self, now: Instant) -> bool {
        self.until.is_some_and(|u| now < u)
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.until
    }

    /// The earlier of two deadlines.
    pub fn and(self, other: Self) -> Self {
        Self {
            until: match (self.until, other.until) {
                (Some(a), Some(b)) => Some(a.min(b)),
                _ => None,
            },
        }
    }
}

/// Lease authority: fresh for [`limits::LEASE_FRESHNESS`] after a renew was sent.
pub fn lease_authority(renew_started: Instant) -> Freshness {
    Freshness::confirmed(renew_started, limits::LEASE_FRESHNESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    const UID: &str = "11111111-1111-4111-8111-111111111111";

    fn term(t: u64, holder: &str) -> Term {
        Term {
            lease_uid: "lease-1".into(),
            transitions: t,
            holder: holder.into(),
        }
    }

    fn record() -> StateRecord {
        StateRecord {
            version: VERSION,
            cluster: UID.into(),
            term: term(1, "pod/aa"),
            writer_pod_uid: "p".into(),
            ..Default::default()
        }
    }

    #[test]
    fn fresh_empty_and_wiped() {
        assert_eq!(decode(UID, false, None), Ok(None));
        assert_eq!(decode(UID, false, Some(b"")), Ok(None));
        assert_eq!(decode(UID, true, None), Err(StateError::Wiped));
        assert_eq!(decode(UID, true, Some(b"")), Err(StateError::Wiped));
    }

    /// A version 1 record in the v0.27.0 shape: seat issuer roots and
    /// retired roots in the keyring, and a key list.
    const V1_RECORD: &str = r#"{"version":1,"cluster":"11111111-1111-4111-8111-111111111111","term":{"lease_uid":"0d6f6c1e-1d1e-4c1b-9f53-3b1b8a1b2c3d","transitions":7,"holder":"racer-abcde/5f0e9c2b"},"writer_pod_uid":"8a7b6c5d-4e3f-4a1b-9c8d-7e6f5a4b3c2d","sequence":41,"membership_version":12,"content_hash":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","membership_hash":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","publication_bytes":2048,"desired_seats":3,"keyring":{"generation":9,"keys":[],"next_rotation":1800000000,"activate_at":0,"roots":[{"der":"MIIBAA==","seat":0,"holder":"8a7b6c5d-4e3f-4a1b-9c8d-7e6f5a4b3c2d","not_after":1800000000,"retain_until":1800000000}],"retired":[{"sha256":"cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc","until":1800000000}]},"committed_at":1790000000,"page_bytes":1048576}"#;

    /// A record from an older release, including one whose body no longer
    /// parses as a current record, is a fresh install rather than a failure.
    /// Only the version decides: the cluster binding of the old record is
    /// not checked, since the record is discarded.
    #[test]
    fn older_versions_reset() {
        assert_eq!(decode(UID, true, Some(V1_RECORD.as_bytes())), Ok(None));
        assert_eq!(decode(UID, false, Some(V1_RECORD.as_bytes())), Ok(None));
        let other = "22222222-2222-4222-8222-222222222222";
        assert_eq!(decode(other, true, Some(V1_RECORD.as_bytes())), Ok(None));
        let mut v1 = serde_json::to_value(record()).unwrap();
        v1["version"] = 1.into();
        assert_eq!(
            decode(UID, true, Some(&serde_json::to_vec(&v1).unwrap())),
            Ok(None)
        );
        assert_eq!(decode(UID, true, Some(br#"{"version":0}"#)), Ok(None));
    }

    /// Current-version records in an older keyring shape, and records
    /// without a numeric version, still fail closed.
    #[test]
    fn malformed_current_records_fail_closed() {
        let mut roots = serde_json::to_value(record()).unwrap();
        roots["keyring"]["roots"] = serde_json::json!([]);
        assert_eq!(
            decode(UID, true, Some(&serde_json::to_vec(&roots).unwrap())),
            Err(StateError::Invalid)
        );
        let mut list = serde_json::to_value(record()).unwrap();
        list["keyring"]["keys"] = serde_json::json!([]);
        assert_eq!(
            decode(UID, true, Some(&serde_json::to_vec(&list).unwrap())),
            Err(StateError::Invalid)
        );
        for body in [&br#"{"cluster":"x"}"#[..], br#"{"version":"1"}"#, b"[]"] {
            assert_eq!(decode(UID, true, Some(body)), Err(StateError::Invalid));
        }
    }

    /// The new primary stamps a fresh record over a version 1 record. An
    /// older release reading it back sees an unknown version and stops,
    /// and the reset record is accepted by a fresh seat.
    #[test]
    fn reset_record_replaces_v1() {
        assert_eq!(decode(UID, true, Some(V1_RECORD.as_bytes())), Ok(None));
        let mut w = Writer::new(term(0, "racer-fghij/aa"));
        assert!(w.observe(None, None).is_ok());
        let fresh = w.stamp(StateRecord::default(), UID, "q", 9);
        let b = encode(&fresh).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&b).unwrap();
        assert_ne!(v["version"], 1);
        assert_eq!(decode(UID, true, Some(&b)).unwrap().unwrap(), fresh);
    }

    /// The page size is optional (older records lack it) and must be a
    /// valid size when present.
    #[test]
    fn page_bytes_optional_and_validated() {
        let r = record();
        let b = encode(&r).unwrap();
        assert!(!String::from_utf8_lossy(&b).contains("page_bytes"));
        let mut sized = r.clone();
        sized.page_bytes = 1 << 20;
        let b = encode(&sized).unwrap();
        assert_eq!(decode(UID, true, Some(&b)).unwrap().unwrap(), sized);
        sized.page_bytes = 3 << 20;
        assert_eq!(
            decode(UID, true, Some(&encode(&sized).unwrap())),
            Err(StateError::Invalid)
        );
    }

    #[test]
    fn roundtrip_and_invalid() {
        let r = record();
        let b = encode(&r).unwrap();
        assert_eq!(decode(UID, true, Some(&b)).unwrap().unwrap(), r);
        assert_eq!(
            decode("22222222-2222-4222-8222-222222222222", true, Some(&b)),
            Err(StateError::ClusterMismatch)
        );
        assert_eq!(decode(UID, true, Some(b"{")), Err(StateError::Invalid));
        let mut v: serde_json::Value = serde_json::from_slice(&b).unwrap();
        v["extra"] = 1.into();
        assert_eq!(
            decode(UID, true, Some(&serde_json::to_vec(&v).unwrap())),
            Err(StateError::Invalid)
        );
        let mut bad = r.clone();
        bad.version = VERSION + 1;
        assert_eq!(
            decode(UID, true, Some(&encode(&bad).unwrap())),
            Err(StateError::Invalid)
        );
        let mut bad = r.clone();
        bad.sequence = 1;
        assert_eq!(
            decode(UID, true, Some(&encode(&bad).unwrap())),
            Err(StateError::Invalid)
        );
        bad.membership_version = 1;
        bad.content_hash = "a".repeat(64);
        bad.membership_hash = "b".repeat(64);
        assert!(
            decode(UID, true, Some(&encode(&bad).unwrap()))
                .unwrap()
                .is_some()
        );
        assert_eq!(
            decode(UID, true, Some(&vec![b' '; MAX_BYTES + 1])),
            Err(StateError::TooLarge)
        );
        let mut big = r;
        big.term.holder = "x".repeat(MAX_BYTES);
        assert_eq!(encode(&big), Err(StateError::TooLarge));
    }

    #[test]
    fn fencing() {
        let r = record();
        assert_eq!(authorize_write(None, &term(1, "a"), None), Ok(()));
        assert_eq!(authorize_write(Some(&r), &term(1, "pod/aa"), None), Ok(()));
        assert_eq!(
            authorize_write(Some(&r), &term(2, "other/bb"), None),
            Ok(())
        );
        assert_eq!(
            authorize_write(Some(&r), &term(0, "pod/aa"), None),
            Err(StateError::StaleTerm)
        );
        // Same transitions, other process of the same Pod.
        assert_eq!(
            authorize_write(Some(&r), &term(1, "pod/bb"), None),
            Err(StateError::StaleTerm)
        );
        let mut replaced = term(5, "pod/aa");
        replaced.lease_uid = "lease-2".into();
        assert_eq!(
            authorize_write(Some(&r), &replaced, None),
            Err(StateError::LeaseReplaced)
        );
        // The stamped Lease is still live: the other UID is dead.
        assert_eq!(
            authorize_write(Some(&r), &replaced, Some("lease-1")),
            Err(StateError::LeaseReplaced)
        );
        // Recreated Lease: the live term takes over, even at lower transitions.
        let mut fresh = term(0, "other/bb");
        fresh.lease_uid = "lease-2".into();
        assert_eq!(authorize_write(Some(&r), &fresh, Some("lease-2")), Ok(()));
    }

    #[test]
    fn live_lease_takes_over_and_dead_lease_is_fenced() {
        let mut new_term = term(0, "other/bb");
        new_term.lease_uid = "lease-2".into();
        let mut newer = Writer::new(new_term.clone());
        assert!(newer.observe(Some(&record()), Some("lease-2")).is_ok());
        let stamped = newer.stamp(record(), UID, "q", 9);
        assert_eq!(check_monotonic(&record(), &stamped), Ok(()));
        // Later reads of its own record need no live UID.
        assert!(newer.observe(Some(&stamped), None).is_ok());
        // The old holder sees the new UID, which is not its own live UID.
        let mut old = Writer::new(term(1, "pod/aa"));
        assert_eq!(
            old.observe(Some(&stamped), Some("lease-2")),
            Err(StateError::LeaseReplaced)
        );
        assert!(!old.may_write());
        // Even with a stale view claiming its Lease is live, it stays fenced.
        assert_eq!(
            old.observe(Some(&record()), Some("lease-1")),
            Err(StateError::StaleTerm)
        );
    }

    #[test]
    fn old_writer_never_retries_after_replacement() {
        let mut old = Writer::new(term(1, "pod/aa"));
        assert!(old.observe(Some(&record()), None).is_ok());
        let mut newer = record();
        newer.term = term(2, "other/bb");
        assert_eq!(old.observe(Some(&newer), None), Err(StateError::StaleTerm));
        assert!(!old.may_write());
        // Even if the old record shows up again, the writer stays fenced.
        assert_eq!(
            old.observe(Some(&record()), None),
            Err(StateError::StaleTerm)
        );
        let stamped = Writer::new(term(2, "other/bb")).stamp(record(), UID, "q", 9);
        assert_eq!(stamped.term.transitions, 2);
        assert_eq!(stamped.writer_pod_uid, "q");
        assert_eq!(stamped.committed_at, 9);
    }

    #[test]
    fn monotonic() {
        let mut a = record();
        a.sequence = 5;
        a.membership_version = 3;
        a.content_hash = "a".repeat(64);
        a.membership_hash = "b".repeat(64);
        let mut b = a.clone();
        assert_eq!(check_monotonic(&a, &b), Ok(()));
        b.sequence = 4;
        assert_eq!(check_monotonic(&a, &b), Err(StateError::Rollback));
        b.sequence = 5;
        b.content_hash = "c".repeat(64);
        assert_eq!(check_monotonic(&a, &b), Err(StateError::Rollback));
        b.sequence = 6;
        assert_eq!(check_monotonic(&a, &b), Ok(()));
        b.membership_hash = "d".repeat(64);
        assert_eq!(check_monotonic(&a, &b), Err(StateError::Rollback));
    }

    #[test]
    fn freshness() {
        let now = Instant::now();
        let f = Freshness::confirmed(now, Duration::from_secs(1));
        assert!(f.fresh(now));
        assert!(!f.fresh(now + Duration::from_secs(1)));
        assert!(!Freshness::none().fresh(now));
        let g = f.and(Freshness::confirmed(now, Duration::from_millis(10)));
        assert!(!g.fresh(now + Duration::from_millis(10)));
        assert!(!f.and(Freshness::none()).fresh(now));
    }
}
