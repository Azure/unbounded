//! Pure `CachePrefill` admission and `.status` formatting rules.
//!
//! Schedulable `CachePrefill` resources (those targeting an admitted cached
//! `ClusterCache` with an object origin and at least one active pool member)
//! are published in [`Publication::prefills`], where the pool's deterministic
//! coordinator node drives snapshot listing, pinning, and `.status` updates.
//! Unschedulable `CachePrefill` resources are omitted from [`Publication`] and
//! have their `Ready=False` `.status` reported directly by the fenced primary.

use super::election::micro_time;
use racer_wire::control::{self as wire, CacheDefinition, Pool, PrefillDefinition, PrefillId};
use serde_json::{Value, json};
use std::{collections::BTreeMap, time::Duration};

/// Maximum condition message bytes written to `CachePrefill.status`.
const MAX_MESSAGE_BYTES: usize = 4096;

/// Condition type reported on `CachePrefill.status.conditions`.
pub const CONDITION_READY: &str = "Ready";

/// Condition reasons shared between authority and dataplane coordinator.
pub const REASON_LISTING: &str = "Listing";
pub const REASON_FILLING: &str = "Filling";
pub const REASON_RESIDENT: &str = "Resident";
pub const REASON_CACHE_NOT_FOUND: &str = "CacheNotFound";
pub const REASON_UNSUPPORTED_CACHE: &str = "UnsupportedCache";
pub const REASON_POOL_EMPTY: &str = "PoolEmpty";
pub const REASON_INVALID_SPEC: &str = "InvalidSpec";
pub const REASON_INSUFFICIENT_CAPACITY: &str = "InsufficientCapacity";
pub const REASON_ORIGIN_OBJECT_CHANGED: &str = "OriginObjectChanged";
pub const REASON_ORIGIN_ERROR: &str = "OriginError";

/// Desired `.status` state for one `CachePrefill`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PrefillStatusReport {
    pub id: PrefillId,
    pub namespace: String,
    pub name: String,
    pub observed_generation: i64,
    pub objects: i64,
    pub total_bytes: i64,
    pub resident_bytes: i64,
    pub ready: bool,
    pub reason: String,
    pub message: String,
}

/// Compact summary of the `.status` currently stored on a `CachePrefill`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ObservedPrefillStatus {
    pub observed_generation: i64,
    pub objects: i64,
    pub total_bytes: i64,
    pub resident_bytes: i64,
    pub condition_count: usize,
    pub ready_status: Option<String>,
    pub ready_reason: Option<String>,
    pub ready_message: Option<String>,
    pub ready_observed_generation: Option<i64>,
    pub ready_transition_time: Option<String>,
}

impl ObservedPrefillStatus {
    /// Parse `.status` from a `CachePrefill` Kubernetes JSON object.
    pub fn from_json(v: &Value) -> Self {
        let s = &v["status"];
        let conditions = s["conditions"].as_array();
        let ready = conditions.and_then(|cs| {
            cs.iter()
                .find(|c| c["type"].as_str() == Some(CONDITION_READY))
        });
        Self {
            observed_generation: s["observedGeneration"].as_i64().unwrap_or(0),
            objects: s["objects"].as_i64().unwrap_or(0),
            total_bytes: s["totalBytes"].as_i64().unwrap_or(0),
            resident_bytes: s["residentBytes"].as_i64().unwrap_or(0),
            condition_count: conditions.map_or(0, Vec::len),
            ready_status: ready.and_then(|c| c["status"].as_str()).map(str::to_owned),
            ready_reason: ready.and_then(|c| c["reason"].as_str()).map(str::to_owned),
            ready_message: ready.and_then(|c| c["message"].as_str()).map(str::to_owned),
            ready_observed_generation: ready.and_then(|c| c["observedGeneration"].as_i64()),
            ready_transition_time: ready
                .and_then(|c| c["lastTransitionTime"].as_str())
                .map(str::to_owned),
        }
    }

    /// True when the stored `.status` already matches `report`.
    pub fn matches(&self, report: &PrefillStatusReport) -> bool {
        let want_status = if report.ready { "True" } else { "False" };
        let total = report.total_bytes.max(0);
        let resident = report.resident_bytes.clamp(0, total);
        let objects = report.objects.max(0);
        let message = bounded_message(&report.message);
        self.condition_count == 1
            && self.observed_generation == report.observed_generation
            && self.objects == objects
            && self.total_bytes == total
            && self.resident_bytes == resident
            && self.ready_status.as_deref() == Some(want_status)
            && self.ready_reason.as_deref() == Some(report.reason.as_str())
            && self.ready_message.as_deref() == Some(message)
            && self.ready_observed_generation == Some(report.observed_generation)
            && self
                .ready_transition_time
                .as_deref()
                .is_some_and(|t| !t.is_empty())
    }
}

/// Compact `CachePrefill` observation stored in primary [`super::primary::Inventory`].
#[derive(Clone, Debug)]
pub struct PrefillInfo {
    pub uid: String,
    pub namespace: String,
    pub name: String,
    pub generation: i64,
    pub deleting: bool,
    pub cache: String,
    pub prefixes: Result<Vec<String>, &'static str>,
    pub status: ObservedPrefillStatus,
}

impl PrefillInfo {
    pub fn from_json(v: &Value) -> Self {
        let meta = &v["metadata"];
        let spec = &v["spec"];
        Self {
            uid: meta["uid"].as_str().unwrap_or_default().to_owned(),
            namespace: meta["namespace"].as_str().unwrap_or_default().to_owned(),
            name: meta["name"].as_str().unwrap_or_default().to_owned(),
            generation: meta["generation"].as_i64().unwrap_or(1).max(1),
            deleting: meta["deletionTimestamp"]
                .as_str()
                .is_some_and(|s| !s.is_empty()),
            cache: spec["cache"].as_str().unwrap_or_default().to_owned(),
            prefixes: parse_prefixes(&spec["prefixes"]),
            status: ObservedPrefillStatus::from_json(v),
        }
    }
}

fn parse_prefixes(v: &Value) -> Result<Vec<String>, &'static str> {
    let Some(items) = v.as_array() else {
        return Err("spec.prefixes must be a non-empty list");
    };
    if items.is_empty() || items.len() > wire::MAX_PREFILL_PREFIXES {
        return Err("spec.prefixes count is out of bounds");
    }
    let mut raw = Vec::with_capacity(items.len());
    for item in items {
        let Some(prefix) = item.as_str() else {
            return Err("spec.prefixes entries must be strings");
        };
        if prefix.is_empty() || prefix.len() > wire::MAX_PREFILL_PREFIX_BYTES {
            return Err("spec.prefixes entry length must be 1..=1024 UTF-8 bytes");
        }
        raw.push(prefix.to_owned());
    }
    let canonical = wire::canonicalize_prefixes(&raw).map_err(|_| "spec.prefixes is invalid")?;
    if canonical.is_empty() {
        return Err("spec.prefixes must not be empty");
    }
    Ok(canonical)
}

/// Output of [`admit`].
#[derive(Clone, Debug, Default)]
pub struct AdmittedPrefills {
    /// Active `PrefillDefinition`s to publish in [`Publication::prefills`].
    pub published: Vec<PrefillDefinition>,
    /// Unschedulable `CachePrefill`s whose `.status` the primary should update
    /// because their observed `.status` does not yet match.
    pub pending_status_updates: Vec<PrefillStatusReport>,
}

/// Admit observed `CachePrefill`s against admitted `caches` and resolved `pools`.
pub fn admit(
    prefills: &BTreeMap<String, PrefillInfo>,
    caches: &[CacheDefinition],
    rejected_caches: &[String],
    pools: &[Pool],
    member_count: usize,
) -> AdmittedPrefills {
    let by_name: BTreeMap<&str, &CacheDefinition> =
        caches.iter().map(|c| (c.name.as_str(), c)).collect();
    let mut pool_nonempty: BTreeMap<&str, bool> = BTreeMap::new();
    for pool in pools {
        let nonempty = match &pool.members {
            Some(members) => !members.is_empty(),
            None => member_count > 0,
        };
        for cid in &pool.caches {
            pool_nonempty.insert(cid.0.as_str(), nonempty);
        }
    }

    let mut published = Vec::new();
    let mut pending_status_updates = Vec::new();

    for info in prefills.values() {
        if info.deleting
            || !wire::valid_uuid(&info.uid)
            || !wire::valid_resource_namespace(&info.namespace)
            || !wire::valid_resource_name(&info.name)
            || info.generation <= 0
        {
            continue;
        }
        let id = PrefillId(info.uid.clone());
        let unscheduled = |reason: &str, message: String| PrefillStatusReport {
            id: id.clone(),
            namespace: info.namespace.clone(),
            name: info.name.clone(),
            observed_generation: info.generation,
            objects: 0,
            total_bytes: 0,
            resident_bytes: 0,
            ready: false,
            reason: reason.to_owned(),
            message,
        };

        let prefixes = match &info.prefixes {
            Ok(prefixes) => prefixes,
            Err(err) => {
                let report = unscheduled(REASON_INVALID_SPEC, (*err).to_owned());
                if !info.status.matches(&report) {
                    pending_status_updates.push(report);
                }
                continue;
            }
        };

        let Some(cache) = by_name.get(info.cache.as_str()).copied() else {
            let report = if rejected_caches.iter().any(|name| name == &info.cache) {
                unscheduled(
                    REASON_UNSUPPORTED_CACHE,
                    format!(
                        "ClusterCache {:?} was rejected during catalog admission",
                        info.cache
                    ),
                )
            } else {
                unscheduled(
                    REASON_CACHE_NOT_FOUND,
                    format!("ClusterCache {:?} was not found", info.cache),
                )
            };
            if !info.status.matches(&report) {
                pending_status_updates.push(report);
            }
            continue;
        };

        if cache.mode.passthrough() {
            let report = unscheduled(
                REASON_UNSUPPORTED_CACHE,
                format!(
                    "ClusterCache {:?} uses passthrough mode and cannot pin objects",
                    info.cache
                ),
            );
            if !info.status.matches(&report) {
                pending_status_updates.push(report);
            }
            continue;
        }

        if cache.origin.is_none() {
            let report = unscheduled(
                REASON_UNSUPPORTED_CACHE,
                format!(
                    "ClusterCache {:?} does not configure an upstream object origin for prefix listing",
                    info.cache
                ),
            );
            if !info.status.matches(&report) {
                pending_status_updates.push(report);
            }
            continue;
        }

        if !pool_nonempty
            .get(cache.id.0.as_str())
            .copied()
            .unwrap_or(false)
        {
            let report = unscheduled(
                REASON_POOL_EMPTY,
                format!(
                    "ClusterCache {:?} currently has no ready Racer nodes in its pool",
                    info.cache
                ),
            );
            if !info.status.matches(&report) {
                pending_status_updates.push(report);
            }
            continue;
        }

        published.push(PrefillDefinition {
            id,
            namespace: info.namespace.clone(),
            name: info.name.clone(),
            generation: u64::try_from(info.generation.max(1)).unwrap_or(1),
            cache: cache.id.clone(),
            prefixes: prefixes.clone(),
        });
    }

    published.sort_by(|a, b| a.id.cmp(&b.id));
    AdmittedPrefills {
        published,
        pending_status_updates,
    }
}

/// Render `unix_secs` as Kubernetes `metav1.Time` (`YYYY-MM-DDTHH:MM:SSZ`).
pub fn rfc3339_secs(unix_secs: u64) -> String {
    let micro = micro_time(Duration::from_secs(unix_secs));
    format!("{}Z", &micro[..19])
}

fn bounded_message(message: &str) -> &str {
    if message.len() <= MAX_MESSAGE_BYTES {
        return message;
    }
    let mut end = MAX_MESSAGE_BYTES;
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    &message[..end]
}

/// Apply `report` to a live `CachePrefill` JSON object if `.status` differs.
/// Returns `None` when the object is terminating, has a different UID, or
/// already carries an identical `.status`.
pub fn with_status(
    current: &Value,
    report: &PrefillStatusReport,
    now_rfc3339: &str,
) -> Option<Value> {
    if current["metadata"]["uid"].as_str() != Some(report.id.0.as_str()) {
        return None;
    }
    if current["metadata"]["deletionTimestamp"]
        .as_str()
        .is_some_and(|s| !s.is_empty())
    {
        return None;
    }
    let observed = ObservedPrefillStatus::from_json(current);
    if observed.matches(report) {
        return None;
    }
    let want_status = if report.ready { "True" } else { "False" };
    let transition_time = if observed.ready_status.as_deref() == Some(want_status) {
        observed
            .ready_transition_time
            .as_deref()
            .filter(|t| !t.is_empty())
            .unwrap_or(now_rfc3339)
    } else {
        now_rfc3339
    };
    let total = report.total_bytes.max(0);
    let resident = report.resident_bytes.clamp(0, total);
    let objects = report.objects.max(0);
    let message = bounded_message(&report.message);

    let mut next = current.clone();
    next["status"] = json!({
        "observedGeneration": report.observed_generation,
        "objects": objects,
        "totalBytes": total,
        "residentBytes": resident,
        "conditions": [{
            "type": CONDITION_READY,
            "status": want_status,
            "observedGeneration": report.observed_generation,
            "lastTransitionTime": transition_time,
            "reason": report.reason,
            "message": message,
        }],
    });
    Some(next)
}

#[cfg(test)]
mod tests {
    use super::*;
    use racer_wire::control::{
        AzureContainerUrl, AzureCredential, CacheId, CacheMode, DEFAULT_PRIORITY, OriginDefinition,
        PoolId,
    };

    const CACHE_UID: &str = "22222222-2222-4222-8222-222222222222";
    const PREFILL_UID: &str = "33333333-3333-4333-8333-333333333333";

    fn azure_cache(mode: CacheMode, with_origin: bool) -> CacheDefinition {
        let (client_socket, origin_socket) = wire::canonical_socket_paths("weights").unwrap();
        let url = AzureContainerUrl::parse("https://acct.blob.core.windows.net/weights").unwrap();
        CacheDefinition {
            id: CacheId(CACHE_UID.into()),
            name: "weights".into(),
            client_socket,
            origin_socket,
            priority: DEFAULT_PRIORITY,
            mode,
            origin: with_origin.then(|| OriginDefinition::azure(url, AzureCredential::Anonymous)),
        }
    }

    fn cr_json(cache: &str, prefixes: Value) -> Value {
        json!({
            "apiVersion": "racer.unbounded-cloud.io/v1alpha1",
            "kind": "CachePrefill",
            "metadata": {
                "uid": PREFILL_UID,
                "namespace": "ml-team",
                "name": "llama-weights",
                "generation": 2,
                "resourceVersion": "11"
            },
            "spec": {
                "cache": cache,
                "prefixes": prefixes
            }
        })
    }

    #[test]
    fn admit_publishes_schedulable_and_canonicalizes_prefixes() {
        let mut inv = BTreeMap::new();
        inv.insert(
            PREFILL_UID.into(),
            PrefillInfo::from_json(&cr_json(
                "weights",
                json!(["models/llama/shard-0", "models/llama/", "configs/"]),
            )),
        );
        let cache = azure_cache(CacheMode::Cached, true);
        let pools = vec![Pool {
            id: PoolId::default_pool(),
            rank: 500,
            caches: vec![cache.id.clone()],
            members: None,
        }];
        let out = admit(&inv, &[cache], &[], &pools, 1);
        assert!(out.pending_status_updates.is_empty());
        assert_eq!(out.published.len(), 1);
        assert_eq!(out.published[0].prefixes, vec!["configs/", "models/llama/"]);
    }

    #[test]
    fn admit_reports_unscheduled_reasons_and_skips_matching_status() {
        let cr = cr_json("missing", json!(["models/"]));
        let mut inv = BTreeMap::new();
        inv.insert(PREFILL_UID.into(), PrefillInfo::from_json(&cr));
        let out = admit(&inv, &[], &[], &[], 0);
        assert!(out.published.is_empty());
        assert_eq!(out.pending_status_updates.len(), 1);
        assert_eq!(out.pending_status_updates[0].reason, REASON_CACHE_NOT_FOUND);

        let updated = with_status(&cr, &out.pending_status_updates[0], "2026-12-14T00:00:00Z")
            .expect("status update");
        inv.insert(PREFILL_UID.into(), PrefillInfo::from_json(&updated));
        let out_again = admit(&inv, &[], &[], &[], 0);
        assert!(out_again.pending_status_updates.is_empty());
    }

    #[test]
    fn admit_rejects_passthrough_uds_origin_and_empty_pool() {
        let mut inv = BTreeMap::new();
        inv.insert(
            PREFILL_UID.into(),
            PrefillInfo::from_json(&cr_json("weights", json!(["models/"]))),
        );

        let passthrough = azure_cache(CacheMode::PassthroughPeers, true);
        let out = admit(
            &inv,
            std::slice::from_ref(&passthrough),
            &[],
            &[Pool {
                id: PoolId::default_pool(),
                rank: 500,
                caches: vec![passthrough.id.clone()],
                members: Some(vec![0]),
            }],
            1,
        );
        assert_eq!(
            out.pending_status_updates[0].reason,
            REASON_UNSUPPORTED_CACHE
        );

        let uds = azure_cache(CacheMode::Cached, false);
        let out = admit(
            &inv,
            std::slice::from_ref(&uds),
            &[],
            &[Pool {
                id: PoolId::default_pool(),
                rank: 500,
                caches: vec![uds.id.clone()],
                members: Some(vec![0]),
            }],
            1,
        );
        assert_eq!(
            out.pending_status_updates[0].reason,
            REASON_UNSUPPORTED_CACHE
        );

        let empty_pool_cache = azure_cache(CacheMode::Cached, true);
        let out = admit(
            &inv,
            std::slice::from_ref(&empty_pool_cache),
            &[],
            &[Pool {
                id: PoolId::default_pool(),
                rank: 500,
                caches: vec![empty_pool_cache.id.clone()],
                members: Some(vec![]),
            }],
            1,
        );
        assert_eq!(out.pending_status_updates[0].reason, REASON_POOL_EMPTY);
    }

    #[test]
    fn with_status_preserves_transition_time_within_same_polarity() {
        let cr = cr_json("weights", json!(["models/"]));
        let filling = PrefillStatusReport {
            id: PrefillId(PREFILL_UID.into()),
            namespace: "ml-team".into(),
            name: "llama-weights".into(),
            observed_generation: 2,
            objects: 4,
            total_bytes: 100,
            resident_bytes: 25,
            ready: false,
            reason: REASON_FILLING.into(),
            message: "25 of 100 bytes resident".into(),
        };
        let v1 = with_status(&cr, &filling, "2026-12-14T01:00:00Z").unwrap();
        assert_eq!(
            v1["status"]["conditions"][0]["lastTransitionTime"],
            "2026-12-14T01:00:00Z"
        );

        let mut more_filling = filling.clone();
        more_filling.resident_bytes = 75;
        let v2 = with_status(&v1, &more_filling, "2026-12-14T01:05:00Z").unwrap();
        assert_eq!(
            v2["status"]["conditions"][0]["lastTransitionTime"],
            "2026-12-14T01:00:00Z"
        );

        let ready = PrefillStatusReport {
            resident_bytes: 100,
            ready: true,
            reason: REASON_RESIDENT.into(),
            message: "all 4 objects resident".into(),
            ..more_filling
        };
        let v3 = with_status(&v2, &ready, "2026-12-14T01:06:00Z").unwrap();
        assert_eq!(
            v3["status"]["conditions"][0]["lastTransitionTime"],
            "2026-12-14T01:06:00Z"
        );
        assert!(with_status(&v3, &ready, "2026-12-14T01:07:00Z").is_none());
    }
}
