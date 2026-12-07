//! Membership from Nodes and managed dataplane Pods.
//!
//! Follows the membership rules of the removed Go controller with one change: a Pod reports
//! its own usable cache capacity and NICs in the `racer.unbounded-cloud.io/report`
//! annotation. Administrator Node annotations win over the report, and the
//! report wins over defaults. Seats never write Nodes.

use super::rails;
use crate::{annotations, kube};
use racer_wire::control::{self as wire, Member, NodeId, RailMapping};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashSet},
    net::IpAddr,
    num::NonZeroU32,
};

/// Node fields used for membership.
#[derive(Clone, Debug, Default)]
pub struct NodeInfo {
    pub name: String,
    pub uid: String,
    pub labels: BTreeMap<String, String>,
    pub annotations: BTreeMap<String, String>,
    pub deleting: bool,
    /// The `Ready` condition, when the Node reports one.
    pub ready: Option<Readiness>,
}

/// A `Ready` condition: whether it is `True`, and its `lastTransitionTime`
/// in Unix seconds when that parsed.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Readiness {
    pub ready: bool,
    pub since_unix: Option<u64>,
}

/// How long a member's Node must report `Ready` other than `True` before the
/// member is dropped. On top of `node-monitor-grace-period` (40 s), a dead
/// member leaves about 70 s after it stops; a quicker restart keeps its place.
pub const NOT_READY_GRACE_SECS: u64 = 30;

impl Readiness {
    /// The `Ready` condition under `status.conditions`, if any.
    pub fn from_json(v: &Value) -> Option<Self> {
        let c = v["status"]["conditions"]
            .as_array()?
            .iter()
            .find(|c| c["type"].as_str() == Some("Ready"))?;
        Some(Self {
            ready: c["status"].as_str() == Some("True"),
            since_unix: c["lastTransitionTime"].as_str().and_then(parse_rfc3339),
        })
    }

    /// Not ready for at least [`NOT_READY_GRACE_SECS`] at `now_unix`. A
    /// condition without a parsable transition time, or one stamped in the
    /// future, does not count: dropping a member needs positive evidence.
    pub fn dead(&self, now_unix: u64) -> bool {
        !self.ready
            && self
                .since_unix
                .and_then(|t| t.checked_add(NOT_READY_GRACE_SECS))
                .is_some_and(|end| now_unix >= end)
    }
}

/// Parse a Kubernetes RFC 3339 UTC timestamp (`2024-01-02T03:04:05Z`, with
/// optional fractional seconds) to Unix seconds.
pub fn parse_rfc3339(s: &str) -> Option<u64> {
    let b = s.as_bytes();
    if b.len() < 20
        || b[4] != b'-'
        || b[7] != b'-'
        || b[10] != b'T'
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    let num = |r: std::ops::Range<usize>| -> Option<u64> {
        let t = &s[r];
        t.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| t.parse().ok())?
    };
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, se) = (num(11..13)?, num(14..16)?, num(17..19)?);
    let rest = &s[19..];
    let rest = match rest.strip_prefix('.') {
        Some(f) => f.trim_start_matches(|c: char| c.is_ascii_digit()),
        None => rest,
    };
    if rest != "Z"
        || !(1..=12).contains(&mo)
        || !(1..=31).contains(&d)
        || h > 23
        || mi > 59
        || se > 60
    {
        return None;
    }
    // Days from civil (Howard Hinnant), proleptic Gregorian.
    let (y, mo) = (y as i64 - i64::from(mo <= 2), mo as i64);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (mo + if mo > 2 { -3 } else { 9 }) + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    u64::try_from(days * 86_400 + (h * 3600 + mi * 60 + se) as i64).ok()
}

/// Controller owner reference.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Owner {
    pub api_version: String,
    pub kind: String,
    pub name: String,
    pub uid: String,
}

/// Pod fields used for membership and authorization.
#[derive(Clone, Debug, Default)]
pub struct PodInfo {
    pub namespace: String,
    #[allow(dead_code)]
    pub name: String,
    pub uid: String,
    pub node_name: String,
    pub pod_ip: String,
    pub phase: String,
    pub deleting: bool,
    pub creation: String,
    pub service_account: String,
    pub owner: Option<Owner>,
    pub annotations: BTreeMap<String, String>,
}

impl NodeInfo {
    pub fn from_json(v: &Value) -> Self {
        Self {
            name: kube::str_at(v, &["metadata", "name"]).into(),
            uid: kube::str_at(v, &["metadata", "uid"]).into(),
            labels: kube::map_at(v, &["metadata", "labels"]),
            annotations: kube::map_at(v, &["metadata", "annotations"]),
            deleting: !kube::str_at(v, &["metadata", "deletionTimestamp"]).is_empty(),
            ready: Readiness::from_json(v),
        }
    }

    /// Eligible to be a member or to enroll.
    pub fn authorized(&self) -> bool {
        !self.name.is_empty()
            && wire::valid_uuid(&self.uid)
            && !self.deleting
            && !self.labels.contains_key(annotations::EXCLUDE)
    }
}

impl PodInfo {
    pub fn from_json(v: &Value) -> Self {
        let owner = v["metadata"]["ownerReferences"]
            .as_array()
            .and_then(|a| a.iter().find(|o| o["controller"].as_bool() == Some(true)))
            .map(|o| Owner {
                api_version: kube::str_at(o, &["apiVersion"]).into(),
                kind: kube::str_at(o, &["kind"]).into(),
                name: kube::str_at(o, &["name"]).into(),
                uid: kube::str_at(o, &["uid"]).into(),
            });
        Self {
            namespace: kube::str_at(v, &["metadata", "namespace"]).into(),
            name: kube::str_at(v, &["metadata", "name"]).into(),
            uid: kube::str_at(v, &["metadata", "uid"]).into(),
            node_name: kube::str_at(v, &["spec", "nodeName"]).into(),
            pod_ip: kube::str_at(v, &["status", "podIP"]).into(),
            phase: kube::str_at(v, &["status", "phase"]).into(),
            deleting: !kube::str_at(v, &["metadata", "deletionTimestamp"]).is_empty(),
            creation: kube::str_at(v, &["metadata", "creationTimestamp"]).into(),
            service_account: kube::str_at(v, &["spec", "serviceAccountName"]).into(),
            owner,
            annotations: kube::map_at(v, &["metadata", "annotations"]),
        }
    }
}

/// The live managed DaemonSet. An empty UID owns nothing.
#[derive(Clone, Debug, Default)]
pub struct Ownership {
    pub namespace: String,
    pub daemonset: String,
    pub uid: String,
    pub service_account: String,
}

impl Ownership {
    /// Whether the managed DaemonSet controls this live Pod.
    pub fn owns(&self, pod: &PodInfo) -> bool {
        let Some(o) = &pod.owner else { return false };
        !self.uid.is_empty()
            && pod.namespace == self.namespace
            && o.api_version == "apps/v1"
            && o.kind == "DaemonSet"
            && o.name == self.daemonset
            && o.uid == self.uid
    }

    /// Managed, live, and running as the dataplane service account.
    pub fn manages(&self, pod: &PodInfo) -> bool {
        self.owns(pod)
            && !pod.uid.is_empty()
            && !pod.deleting
            && !pod.node_name.is_empty()
            && pod.service_account == self.service_account
            && pod.phase != "Failed"
            && pod.phase != "Succeeded"
    }
}

/// Address of an eligible Pod on `node`.
fn endpoint_ip(pod: &PodInfo, ownership: &Ownership, node: &str) -> Option<IpAddr> {
    if pod.node_name != node || !ownership.manages(pod) {
        return None;
    }
    let ip: IpAddr = pod.pod_ip.parse().ok()?;
    Some(ip)
}

/// Newest eligible Pod on `node`, ties by UID.
pub fn select_pod<'a>(
    pods: &'a [PodInfo],
    ownership: &Ownership,
    node: &str,
) -> Option<(&'a PodInfo, IpAddr)> {
    let mut best: Option<(&PodInfo, IpAddr)> = None;
    for p in pods {
        if let Some(ip) = endpoint_ip(p, ownership, node)
            && best.is_none_or(|(b, _)| {
                (p.creation.as_str(), p.uid.as_str()) > (b.creation.as_str(), b.uid.as_str())
            })
        {
            best = Some((p, ip));
        }
    }
    best
}

/// Previously published members.
pub type History = BTreeMap<String, Member>;

/// One membership input diagnostic.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Diagnostic {
    pub object: String,
    pub field: &'static str,
}

/// Membership candidate.
#[derive(Debug, Default)]
pub struct Result {
    pub members: History,
    pub diagnostics: Vec<Diagnostic>,
    /// Nodes that would join but [`Joins`] holds back. They count toward
    /// seat sizing, which must not shrink while they wait.
    pub pending: usize,
}

/// When a Node that is not yet a member (not in `accepted`) may join; members
/// are never held back. A dataplane accepts peer links only after it applied
/// a publication, so listing it earlier makes peers fail toward it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Joins {
    /// Admit a new Node only once its selected Pod carries the report
    /// annotation, which the dataplane writes after its peer listener opens.
    pub require_report: bool,
    /// Defer every new Node to a later pass (the join hold-down), so joins
    /// are batched into at most one membership version per hold.
    pub hold: bool,
}

/// Membership failures.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MembersError {
    Invalid,
    TooLarge,
}

/// Where a member's placement weight comes from; see [`weigh`].
#[derive(Clone, Copy, Debug)]
enum Weight {
    /// The Node annotation, relative to [`wire::DEFAULT_SHARES`].
    Admin(NonZeroU32),
    /// Reported usable cache bytes.
    Capacity(u64),
    /// No capacity known: an older Pod, or a new Node without a report.
    Unknown,
    /// No report yet from a member, as while its Pod restarts: keep its
    /// published weight, so the restart does not move pages.
    Keep(NonZeroU32),
    /// An invalid report or annotation: keep the member's published weight
    /// without holding the others back until someone fixes it.
    Invalid(NonZeroU32),
}

struct Attributes {
    weight: Weight,
    rails: Vec<RailMapping>,
}

fn attributes(
    node: &NodeInfo,
    report: Option<&str>,
    previous: Option<&Member>,
) -> std::result::Result<Attributes, &'static str> {
    let mut out = Attributes {
        weight: previous.map_or(Weight::Unknown, |p| Weight::Keep(p.shares)),
        rails: Vec::new(),
    };
    if let Some(r) = report {
        let r = rails::parse_report(r).map_err(|_| "report")?;
        out.weight = match r.capacity_bytes {
            0 => Weight::Unknown,
            c => Weight::Capacity(c),
        };
        out.rails = r.rdma_nics;
    }
    if let Some(v) = node.annotations.get(annotations::SHARES) {
        if v.is_empty() || v.starts_with('+') || !v.bytes().all(|b| b.is_ascii_digit()) {
            return Err("shares");
        }
        out.weight = Weight::Admin(
            v.parse::<u32>()
                .ok()
                .and_then(NonZeroU32::new)
                .ok_or("shares")?,
        );
    }
    if let Some(v) = node.annotations.get(annotations::RDMA_NICS) {
        out.rails = rails::parse_nics_str(v).map_err(|_| "rdma_nics")?;
    }
    Ok(out)
}

/// Weight of the median-capacity member when weights follow capacity, so
/// an annotation keeps its meaning: [`wire::DEFAULT_SHARES`] is one median node.
const MEDIAN_SHARES: u32 = 16;

/// `16 * 2^(q/4)` rounded, for quarter octaves `q` from -8 to 8 around the
/// median capacity.
const CAPACITY_SHARES: [u32; 17] = [
    4, 5, 6, 7, 8, 10, 11, 13, 16, 19, 23, 27, 32, 38, 45, 54, 64,
];

/// Boundaries between adjacent [`CAPACITY_SHARES`]: `2^(n/8)` of the median
/// for odd `n` from -15 to 15, in 1/65536 units.
const CAPACITY_BOUNDS: [u64; 16] = [
    17867, 21247, 25268, 30048, 35734, 42495, 50535, 60097, 71468, 84990, 101070, 120194, 142935,
    169979, 202141, 240387,
];

/// Placement weight for `capacity` relative to the `median`: the nearest
/// quarter octave, within a factor of 4 either way.
fn capacity_shares(capacity: u64, median: u64) -> NonZeroU32 {
    let step = CAPACITY_BOUNDS
        .iter()
        .filter(|b| u128::from(capacity) << 16 >= u128::from(median) * u128::from(**b))
        .count();
    NonZeroU32::new(CAPACITY_SHARES[step]).expect("nonzero")
}

/// Set each member's placement weight.
///
/// When every member with a usable report gives its capacity, weights follow
/// capacity: [`MEDIAN_SHARES`] for the median, see [`capacity_shares`], and
/// annotations scale to match. Otherwise, as in mixed-version clusters, they
/// are [`wire::DEFAULT_SHARES`] or the annotation. Members without a usable
/// report keep their weight either way, and while one has no report yet, so
/// do the other `accepted` members: the median moving must not move pages
/// during a Pod restart.
fn weigh(members: &mut History, weights: &[(String, Weight)], accepted: &History) {
    let mut capacities: Vec<u64> = weights
        .iter()
        .filter_map(|(_, w)| match w {
            Weight::Capacity(c) => Some(*c),
            _ => None,
        })
        .collect();
    capacities.sort_unstable();
    let median = capacities
        .get(capacities.len().saturating_sub(1) / 2)
        .copied()
        .filter(|_| !weights.iter().any(|(_, w)| matches!(w, Weight::Unknown)));
    let held = weights.iter().any(|(_, w)| matches!(w, Weight::Keep(_)));
    let default = NonZeroU32::new(wire::DEFAULT_SHARES).expect("nonzero");
    for (uid, weight) in weights {
        let shares = match (*weight, median, accepted.get(uid)) {
            (Weight::Keep(a) | Weight::Invalid(a), _, _) => a,
            (_, _, Some(p)) if held => p.shares,
            (Weight::Admin(a), Some(_), _) => a.saturating_mul(
                NonZeroU32::new(MEDIAN_SHARES / wire::DEFAULT_SHARES).expect("nonzero"),
            ),
            (Weight::Admin(a), None, _) => a,
            (Weight::Capacity(c), Some(median), _) => capacity_shares(c, median),
            (Weight::Capacity(_) | Weight::Unknown, _, _) => default,
        };
        if let Some(m) = members.get_mut(uid) {
            m.shares = shares;
        }
    }
}

/// Build membership. `pods_by_node` groups Pods by `spec.nodeName`.
/// With a wall time `now_unix` (Unix seconds), a
/// Node whose `Ready` condition has not been `True` for
/// [`NOT_READY_GRACE_SECS`] is left out (diagnostic `ready`), even if it was
/// a member. Pod readiness is not used: a `/readyz` probe depends on
/// membership, so it would keep a new Pod out forever.
///
/// `joins` decides when a Node outside `accepted` may join; see [`Joins`].
pub fn reconcile(
    nodes: &[NodeInfo],
    pods_by_node: &BTreeMap<String, Vec<PodInfo>>,
    ownership: &Ownership,
    peer_port: u16,
    accepted: &History,
    now_unix: Option<u64>,
    joins: Joins,
) -> std::result::Result<Result, MembersError> {
    if peer_port == 0 {
        return Err(MembersError::Invalid);
    }
    let mut nodes: Vec<&NodeInfo> = nodes.iter().collect();
    nodes.sort_by(|a, b| a.uid.cmp(&b.uid));
    let mut result = Result::default();
    let mut weights = Vec::new();
    let (mut ids, mut names) = (HashSet::new(), HashSet::new());
    let empty = Vec::new();
    for node in nodes {
        if !wire::valid_uuid(&node.uid)
            || node.name.is_empty()
            || !ids.insert(&node.uid)
            || !names.insert(&node.name)
        {
            return Err(MembersError::Invalid);
        }
        if !node.authorized() {
            continue;
        }
        let previous = accepted.get(&node.uid);
        let pods = pods_by_node.get(&node.name).unwrap_or(&empty);
        let selected = select_pod(pods, ownership, &node.name);
        if let Some(now) = now_unix
            && node.ready.is_some_and(|r| r.dead(now))
        {
            result.diagnostics.push(Diagnostic {
                object: node.name.clone(),
                field: "ready",
            });
            continue;
        }
        let report = selected
            .and_then(|(p, _)| p.annotations.get(annotations::REPORT))
            .map(String::as_str);
        let attrs = match attributes(node, report, previous) {
            Ok(a) => Some(a),
            Err(field) => {
                result.diagnostics.push(Diagnostic {
                    object: node.name.clone(),
                    field,
                });
                previous.map(|p| Attributes {
                    weight: Weight::Invalid(p.shares),
                    rails: p.rails.clone(),
                })
            }
        };
        let endpoint = match selected {
            Some((_, ip)) => Some(core::net::SocketAddr::new(ip, peer_port).to_string()),
            None => {
                result.diagnostics.push(Diagnostic {
                    object: node.name.clone(),
                    field: "peer_endpoint",
                });
                previous.map(|p| p.peer_endpoint.clone())
            }
        };
        let (Some(attrs), Some(endpoint)) = (attrs, endpoint) else {
            continue;
        };
        if previous.is_none() {
            if joins.require_report && report.is_none() {
                // Not serving yet: no listener behind the endpoint.
                result.diagnostics.push(Diagnostic {
                    object: node.name.clone(),
                    field: "serving",
                });
                result.pending += 1;
                continue;
            }
            if joins.hold {
                result.pending += 1;
                continue;
            }
        }
        let site = node
            .labels
            .get(annotations::SITE)
            .cloned()
            .unwrap_or_default();
        let mut rails = attrs.rails;
        if wire::normalize_rails(&mut rails).is_err()
            || wire::validate_member_metadata(&endpoint, &site).is_err()
        {
            result.diagnostics.push(Diagnostic {
                object: node.name.clone(),
                field: "member",
            });
            if let Some(p) = previous {
                result.members.insert(node.uid.clone(), p.clone());
                weights.push((node.uid.clone(), Weight::Invalid(p.shares)));
            }
            continue;
        }
        result.members.insert(
            node.uid.clone(),
            Member {
                node: NodeId(node.uid.clone()),
                shares: NonZeroU32::MIN,
                peer_endpoint: endpoint,
                rails,
                site,
            },
        );
        weights.push((node.uid.clone(), attrs.weight));
    }
    if result.members.len() > wire::MAX_MEMBERS {
        return Err(MembersError::TooLarge);
    }
    weigh(&mut result.members, &weights, accepted);
    Ok(result)
}

/// Distinct Nodes with an eligible Pod, for seat sizing.
pub fn eligible_nodes(pods: &[PodInfo], ownership: &Ownership) -> usize {
    pods.iter()
        .filter(|p| ownership.manages(p) && p.pod_ip.parse::<IpAddr>().is_ok())
        .map(|p| p.node_name.as_str())
        .collect::<HashSet<_>>()
        .len()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Readiness not consulted, no join gate.
    fn plain(
        nodes: &[NodeInfo],
        pods: &BTreeMap<String, Vec<PodInfo>>,
        ownership: &Ownership,
        port: u16,
        accepted: &History,
    ) -> std::result::Result<Result, MembersError> {
        reconcile(
            nodes,
            pods,
            ownership,
            port,
            accepted,
            None,
            Joins::default(),
        )
    }

    fn gated(
        nodes: &[NodeInfo],
        pods: &BTreeMap<String, Vec<PodInfo>>,
        accepted: &History,
        now: Option<u64>,
        joins: Joins,
    ) -> std::result::Result<Result, MembersError> {
        reconcile(nodes, pods, &own(), 1, accepted, now, joins)
    }

    const DS: &str = "dddddddd-dddd-4ddd-8ddd-dddddddddddd";

    fn own() -> Ownership {
        Ownership {
            namespace: "ns".into(),
            daemonset: "racer".into(),
            uid: DS.into(),
            service_account: "racer".into(),
        }
    }

    fn node(n: u8) -> NodeInfo {
        NodeInfo {
            name: format!("n{n}"),
            uid: format!("{n:08x}-0000-4000-8000-000000000000"),
            ..Default::default()
        }
    }

    fn pod(node: &str, ip: &str, created: &str, uid: &str) -> PodInfo {
        PodInfo {
            namespace: "ns".into(),
            name: format!("p-{uid}"),
            uid: uid.into(),
            node_name: node.into(),
            pod_ip: ip.into(),
            phase: "Running".into(),
            creation: created.into(),
            service_account: "racer".into(),
            owner: Some(Owner {
                api_version: "apps/v1".into(),
                kind: "DaemonSet".into(),
                name: "racer".into(),
                uid: DS.into(),
            }),
            ..Default::default()
        }
    }

    fn by_node(pods: Vec<PodInfo>) -> BTreeMap<String, Vec<PodInfo>> {
        let mut m: BTreeMap<String, Vec<PodInfo>> = BTreeMap::new();
        for p in pods {
            m.entry(p.node_name.clone()).or_default().push(p);
        }
        m
    }

    #[test]
    fn precedence_admin_over_report_over_default() {
        let mut a = node(1);
        let b = node(2);
        let mut pa = pod("n1", "10.0.0.1", "2024-01-01T00:00:00Z", "a");
        pa.annotations.insert(
            annotations::REPORT.into(),
            r#"{"shares":7,"rdma_nics":[{"device":"d","port":1,"rail":3}],"capacity_bytes":1000}"#
                .into(),
        );
        let mut pb = pod("n2", "10.0.0.2", "2024-01-01T00:00:00Z", "b");
        pb.annotations.insert(
            annotations::REPORT.into(),
            r#"{"shares":9,"rdma_nics":[],"capacity_bytes":4000}"#.into(),
        );
        a.annotations.insert(annotations::SHARES.into(), "2".into());
        a.labels.insert(annotations::SITE.into(), "west".into());
        let r = plain(
            &[a.clone(), b.clone(), node(3)],
            &by_node(vec![pa, pb]),
            &own(),
            8082,
            &History::new(),
        )
        .unwrap();
        let ma = &r.members[&a.uid];
        // The annotation scales to the median weight of 16: 2 is half a median node.
        assert_eq!(ma.shares.get(), 8);
        assert_eq!(ma.rails.len(), 1);
        assert_eq!(ma.site, "west");
        assert_eq!(ma.peer_endpoint, "10.0.0.1:8082");
        // The only reported capacity is the median.
        assert_eq!(r.members[&b.uid].shares.get(), 16);
        // Node 3 has no Pod and no history.
        assert_eq!(r.members.len(), 2);
        assert!(r.diagnostics.iter().any(|d| d.object == "n3"));
    }

    #[test]
    fn maximum_report_preserved_in_membership() {
        let a = node(1);
        let report = rails::tests::max_report();
        let mut p = pod("n1", "10.0.0.1", "2024-01-01T00:00:00Z", "a");
        p.annotations.insert(
            annotations::REPORT.into(),
            rails::encode_report(&report).unwrap(),
        );
        let r = plain(
            std::slice::from_ref(&a),
            &by_node(vec![p]),
            &own(),
            1,
            &History::new(),
        )
        .unwrap();
        assert!(r.diagnostics.iter().all(|d| d.field != "report"));
        let m = &r.members[&a.uid];
        assert_eq!(m.shares.get(), 16);
        assert_eq!(m.rails, report.rdma_nics);
    }

    #[test]
    fn history_survives_gaps_and_bad_input() {
        let a = node(1);
        let p = pod("n1", "10.0.0.1", "t1", "a");
        let first = plain(
            std::slice::from_ref(&a),
            &by_node(vec![p.clone()]),
            &own(),
            1,
            &History::new(),
        )
        .unwrap();
        // Pod gone: keep previous endpoint.
        let gap = plain(
            std::slice::from_ref(&a),
            &BTreeMap::new(),
            &own(),
            1,
            &first.members,
        )
        .unwrap();
        assert_eq!(gap.members[&a.uid].peer_endpoint, "10.0.0.1:1");
        // Malformed report: keep previous attributes, new endpoint.
        let mut bad = pod("n1", "10.0.0.9", "t2", "b");
        bad.annotations
            .insert(annotations::REPORT.into(), "{".into());
        let r = plain(
            std::slice::from_ref(&a),
            &by_node(vec![bad.clone()]),
            &own(),
            1,
            &first.members,
        )
        .unwrap();
        assert_eq!(r.members[&a.uid].shares.get(), wire::DEFAULT_SHARES);
        assert_eq!(r.members[&a.uid].peer_endpoint, "10.0.0.9:1");
        // Never admitted with bad input: omitted.
        let r = plain(&[a], &by_node(vec![bad]), &own(), 1, &History::new()).unwrap();
        assert!(r.members.is_empty());
    }

    #[test]
    fn ownership_exclusion_and_selection() {
        let mut a = node(1);
        let old = pod("n1", "10.0.0.1", "2024-01-01T00:00:00Z", "a");
        let new = pod("n1", "10.0.0.2", "2024-01-02T00:00:00Z", "b");
        let mut foreign = pod("n1", "10.0.0.3", "2025-01-01T00:00:00Z", "c");
        foreign.owner.as_mut().unwrap().uid = "other".into();
        let mut dying = pod("n1", "10.0.0.4", "2026-01-01T00:00:00Z", "d");
        dying.deleting = true;
        let mut wrong_sa = pod("n1", "10.0.0.5", "2026-01-01T00:00:00Z", "e");
        wrong_sa.service_account = "x".into();
        let pods = vec![old, new, foreign, dying, wrong_sa];
        let r = plain(
            std::slice::from_ref(&a),
            &by_node(pods.clone()),
            &own(),
            1,
            &History::new(),
        )
        .unwrap();
        assert_eq!(r.members[&a.uid].peer_endpoint, "10.0.0.2:1");
        assert_eq!(eligible_nodes(&pods, &own()), 1);
        a.labels.insert(annotations::EXCLUDE.into(), String::new());
        let r = plain(
            std::slice::from_ref(&a),
            &by_node(pods.clone()),
            &own(),
            1,
            &History::new(),
        )
        .unwrap();
        assert!(r.members.is_empty());
        let none = Ownership {
            uid: String::new(),
            ..own()
        };
        assert_eq!(eligible_nodes(&pods, &none), 0);
    }

    #[test]
    fn duplicate_identity_fails() {
        let a = node(1);
        assert_eq!(
            plain(
                &[a.clone(), a],
                &BTreeMap::new(),
                &own(),
                1,
                &History::new()
            )
            .unwrap_err(),
            MembersError::Invalid
        );
        assert_eq!(
            plain(&[], &BTreeMap::new(), &own(), 0, &History::new()).unwrap_err(),
            MembersError::Invalid
        );
    }

    #[test]
    fn json_parsing() {
        let v = serde_json::json!({
            "metadata": {"name":"p","namespace":"ns","uid":"u","creationTimestamp":"t",
                "ownerReferences":[{"apiVersion":"apps/v1","kind":"DaemonSet","name":"racer","uid":DS,"controller":true}]},
            "spec": {"nodeName":"n1","serviceAccountName":"racer"},
            "status": {"podIP":"10.1.1.1","phase":"Running"}
        });
        let p = PodInfo::from_json(&v);
        assert!(own().manages(&p));
        assert_eq!(p.pod_ip, "10.1.1.1");
        let n = NodeInfo::from_json(
            &serde_json::json!({"metadata":{"name":"n","uid":"x","deletionTimestamp":"t"}}),
        );
        assert!(n.deleting && !n.authorized());
    }

    #[test]
    fn rfc3339_parsing() {
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339("2024-02-29T12:34:56Z"), Some(1_709_210_096));
        assert_eq!(
            parse_rfc3339("2024-02-29T12:34:56.789Z"),
            Some(1_709_210_096)
        );
        assert_eq!(parse_rfc3339("2000-03-01T00:00:00Z"), Some(951_868_800));
        for bad in [
            "",
            "t1",
            "2024-02-29 12:34:56Z",
            "2024-02-29T12:34:56+01:00",
            "2024-13-01T00:00:00Z",
            "2024-00-01T00:00:00Z",
            "2024-01-01T24:00:00Z",
            "2024-01-01T00:00:00",
            "2024-01-01T00:00:0xZ",
            "1969-12-31T23:59:59Z",
        ] {
            assert_eq!(parse_rfc3339(bad), None, "{bad}");
        }
    }

    #[test]
    fn node_ready_condition_parsing() {
        let n = NodeInfo::from_json(&serde_json::json!({
            "metadata": {"name": "n", "uid": "x"},
            "status": {"conditions": [
                {"type": "MemoryPressure", "status": "False"},
                {"type": "Ready", "status": "Unknown", "lastTransitionTime": "1970-01-01T00:01:40Z"}
            ]}
        }));
        assert_eq!(
            n.ready,
            Some(Readiness {
                ready: false,
                since_unix: Some(100)
            })
        );
        let n = NodeInfo::from_json(&serde_json::json!({
            "metadata": {"name": "n", "uid": "x"},
            "status": {"conditions": [{"type": "Ready", "status": "True"}]}
        }));
        assert_eq!(
            n.ready,
            Some(Readiness {
                ready: true,
                since_unix: None
            })
        );
        let n = NodeInfo::from_json(&serde_json::json!({"metadata": {"name": "n", "uid": "x"}}));
        assert_eq!(n.ready, None);
    }

    #[test]
    fn readiness_needs_grace_and_a_time() {
        let down = |since| Readiness {
            ready: false,
            since_unix: since,
        };
        assert!(!down(Some(100)).dead(100));
        assert!(!down(Some(100)).dead(100 + NOT_READY_GRACE_SECS - 1));
        assert!(down(Some(100)).dead(100 + NOT_READY_GRACE_SECS));
        // A future stamp (clock skew) and an unparsable one are not evidence.
        assert!(!down(Some(10_000)).dead(100));
        assert!(!down(None).dead(u64::MAX));
        assert!(
            !Readiness {
                ready: true,
                since_unix: Some(0)
            }
            .dead(10_000)
        );
        assert!(!down(Some(u64::MAX)).dead(u64::MAX));
    }

    #[test]
    fn dead_nodes_leave_and_return() {
        let (a, mut b) = (node(1), node(2));
        let pods = by_node(vec![
            pod("n1", "10.0.0.1", "t", "a"),
            pod("n2", "10.0.0.2", "t", "b"),
        ]);
        let at = |nodes: &[NodeInfo], h: &History, now| {
            gated(nodes, &pods, h, now, Joins::default()).unwrap()
        };
        let first = at(&[a.clone(), b.clone()], &History::new(), Some(1000));
        assert_eq!(first.members.len(), 2);
        // Not ready, within the grace: kept.
        b.ready = Some(Readiness {
            ready: false,
            since_unix: Some(1000),
        });
        let r = at(&[a.clone(), b.clone()], &first.members, Some(1010));
        assert_eq!(r.members.len(), 2);
        // Past the grace: dropped even though it was a member.
        let r = at(
            &[a.clone(), b.clone()],
            &first.members,
            Some(1000 + NOT_READY_GRACE_SECS),
        );
        assert_eq!(r.members.len(), 1);
        assert!(r.members.contains_key(&a.uid));
        assert!(
            r.diagnostics
                .iter()
                .any(|d| d.object == "n2" && d.field == "ready")
        );
        // Without a time, readiness is not consulted.
        assert_eq!(
            at(&[a.clone(), b.clone()], &first.members, None)
                .members
                .len(),
            2
        );
        // Ready again: back with the same attributes.
        b.ready = Some(Readiness {
            ready: true,
            since_unix: Some(1100),
        });
        let back = at(&[a, b.clone()], &r.members, Some(1100));
        let (was, now) = (&first.members[&b.uid], &back.members[&b.uid]);
        assert_eq!(
            (&was.peer_endpoint, was.shares),
            (&now.peer_endpoint, now.shares)
        );
    }

    #[test]
    fn not_ready_within_grace_still_joins() {
        let mut a = node(1);
        a.ready = Some(Readiness {
            ready: false,
            since_unix: Some(1000),
        });
        let pods = by_node(vec![pod("n1", "10.0.0.1", "t", "a")]);
        let r = gated(
            std::slice::from_ref(&a),
            &pods,
            &History::new(),
            Some(1001),
            Joins::default(),
        )
        .unwrap();
        assert_eq!(r.members.len(), 1);
    }

    fn reported(mut p: PodInfo) -> PodInfo {
        p.annotations.insert(
            annotations::REPORT.into(),
            r#"{"shares":3,"rdma_nics":[]}"#.into(),
        );
        p
    }

    /// A new Node joins only once its Pod reports, which
    /// the dataplane does after its peer listener is open.
    #[test]
    fn new_nodes_join_once_serving() {
        let (a, b) = (node(1), node(2));
        let gate = Joins {
            require_report: true,
            hold: false,
        };
        let pods = by_node(vec![
            reported(pod("n1", "10.0.0.1", "t", "a")),
            pod("n2", "10.0.0.2", "t", "b"),
        ]);
        let nodes = [a.clone(), b.clone()];
        let r = gated(&nodes, &pods, &History::new(), None, gate).unwrap();
        assert_eq!(r.members.keys().collect::<Vec<_>>(), vec![&a.uid]);
        assert_eq!(r.members[&a.uid].shares.get(), wire::DEFAULT_SHARES);
        assert_eq!(r.pending, 1);
        assert!(
            r.diagnostics
                .iter()
                .any(|d| d.object == "n2" && d.field == "serving")
        );
        // Without the gate (the old rule) it joins at once.
        let r = gated(&nodes, &pods, &History::new(), None, Joins::default()).unwrap();
        assert_eq!((r.members.len(), r.pending), (2, 0));
        // A member stays one without a report: a new Pod (rollout) or a
        // restarted process must not cause membership churn.
        let r2 = gated(&nodes, &pods, &r.members, None, gate).unwrap();
        assert_eq!((r2.members.len(), r2.pending), (2, 0));
        // A Node without an eligible Pod is not pending.
        let r = gated(&nodes, &BTreeMap::new(), &History::new(), None, gate).unwrap();
        assert_eq!((r.members.len(), r.pending), (0, 0));
    }

    /// The hold defers every new Node but never touches members.
    #[test]
    fn hold_defers_only_new_nodes() {
        let (a, b) = (node(1), node(2));
        let pods = by_node(vec![
            reported(pod("n1", "10.0.0.1", "t", "a")),
            reported(pod("n2", "10.0.0.2", "t", "b")),
        ]);
        let hold = Joins {
            require_report: true,
            hold: true,
        };
        let first = gated(
            std::slice::from_ref(&a),
            &pods,
            &History::new(),
            None,
            Joins::default(),
        )
        .unwrap();
        let r = gated(&[a.clone(), b.clone()], &pods, &first.members, None, hold).unwrap();
        assert_eq!((r.members.len(), r.pending), (1, 1));
        assert!(r.members.contains_key(&a.uid));
        // Dead members still leave during a hold.
        let mut dead = a.clone();
        dead.ready = Some(Readiness {
            ready: false,
            since_unix: Some(0),
        });
        let r = gated(&[dead, b], &pods, &first.members, Some(1000), hold).unwrap();
        assert_eq!((r.members.len(), r.pending), (0, 1));
    }

    /// Members with `capacity_bytes` in `GiB`; `None` reports without it.
    fn weighed(
        capacities: &[Option<u64>],
        annotated: &[(usize, &str)],
        accepted: &History,
    ) -> Vec<u32> {
        let mut nodes: Vec<_> = (0..capacities.len()).map(|i| node(i as u8)).collect();
        for (i, v) in annotated {
            nodes[*i]
                .annotations
                .insert(annotations::SHARES.into(), (*v).into());
        }
        let pods = capacities
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let mut p = pod(
                    &format!("n{i}"),
                    &format!("10.0.0.{i}"),
                    "t",
                    &format!("p{i}"),
                );
                let report = match c {
                    Some(gib) => format!(r#"{{"rdma_nics":[],"capacity_bytes":{}}}"#, gib << 30),
                    None => r#"{"shares":4,"rdma_nics":[]}"#.into(),
                };
                p.annotations.insert(annotations::REPORT.into(), report);
                p
            })
            .collect();
        let r = plain(&nodes, &by_node(pods), &own(), 1, accepted).unwrap();
        nodes
            .iter()
            .map(|n| r.members[&n.uid].shares.get())
            .collect()
    }

    /// Weights follow capacity relative to the median, in quarter octaves
    /// within a factor of 4 either way.
    #[test]
    fn capacity_weights_are_relative_quantized_and_clamped() {
        let h = History::new();
        // Equal and nearly equal capacities weigh the same.
        assert_eq!(weighed(&[Some(1000); 3], &[], &h), vec![16; 3]);
        assert_eq!(
            weighed(&[Some(1000), Some(1080), Some(920)], &[], &h),
            vec![16; 3]
        );
        // Double and half the median.
        assert_eq!(
            weighed(&[Some(500), Some(1000), Some(2000)], &[], &h),
            vec![8, 16, 32]
        );
        // Clamped at a factor of 4.
        assert_eq!(
            weighed(&[Some(1), Some(1000), Some(1000), Some(1_000_000)], &[], &h),
            vec![4, 16, 16, 64]
        );
        // The lower median of an even count.
        assert_eq!(weighed(&[Some(1000), Some(2000)], &[], &h), vec![16, 32]);
        // Every quarter octave has its own weight.
        for (q, want) in CAPACITY_SHARES.iter().enumerate() {
            let ratio = 2f64.powf((q as f64 - 8.0) / 4.0);
            assert_eq!(
                capacity_shares((ratio * 1e12) as u64, 1_000_000_000_000).get(),
                *want,
                "{q}"
            );
        }
        // Boundaries sit at eighth octaves.
        assert_eq!(capacity_shares(71_467, 65_536).get(), 16);
        assert_eq!(capacity_shares(71_468, 65_536).get(), 19);
        assert_eq!(capacity_shares(u64::MAX, 1).get(), 64);
        assert_eq!(capacity_shares(1, u64::MAX).get(), 4);
    }

    /// One member without capacity, such as an older dataplane, makes every
    /// weight the default.
    #[test]
    fn missing_capacity_weighs_uniformly() {
        let h = History::new();
        assert_eq!(
            weighed(&[Some(500), None, Some(2000)], &[], &h),
            vec![wire::DEFAULT_SHARES; 3]
        );
        assert_eq!(
            weighed(&[None, None], &[], &h),
            vec![wire::DEFAULT_SHARES; 2]
        );
        // The annotation keeps its meaning either way: 8 is twice a default node.
        assert_eq!(
            weighed(&[Some(500), None, Some(2000)], &[(0, "8")], &h),
            vec![8, 4, 4]
        );
        assert_eq!(
            weighed(&[Some(500), Some(1000), Some(2000)], &[(0, "8")], &h),
            vec![32, 16, 32]
        );
        // An annotated Node needs no capacity.
        assert_eq!(
            weighed(&[None, Some(1000), Some(2000)], &[(0, "1")], &h),
            vec![4, 16, 32]
        );
    }

    /// While a member's Pod has not reported, as during a restart, every
    /// member keeps its weight; a new member is weighed at once.
    #[test]
    fn unreported_member_keeps_its_weight() {
        let first = {
            let nodes: Vec<_> = (0..3).map(node).collect();
            let pods = (0..3u64)
                .map(|i| {
                    let mut p = pod(
                        &format!("n{i}"),
                        &format!("10.0.0.{i}"),
                        "t",
                        &format!("p{i}"),
                    );
                    p.annotations.insert(
                        annotations::REPORT.into(),
                        format!(
                            r#"{{"rdma_nics":[],"capacity_bytes":{}}}"#,
                            (500u64 << i) << 30
                        ),
                    );
                    p
                })
                .collect();
            plain(&nodes, &by_node(pods), &own(), 1, &History::new()).unwrap()
        };
        let weights = |r: &Result| -> Vec<u32> {
            (0..3)
                .map(|i| r.members[&node(i).uid].shares.get())
                .collect()
        };
        assert_eq!(weights(&first), vec![8, 16, 32]);
        // Node 2 has a new Pod without a report.
        let nodes: Vec<_> = (0..3).map(node).collect();
        let mut pods = Vec::new();
        for i in 0..2u64 {
            let mut p = pod(
                &format!("n{i}"),
                &format!("10.0.0.{i}"),
                "t",
                &format!("p{i}"),
            );
            p.annotations.insert(
                annotations::REPORT.into(),
                format!(
                    r#"{{"rdma_nics":[],"capacity_bytes":{}}}"#,
                    (500u64 << i) << 30
                ),
            );
            pods.push(p);
        }
        pods.push(pod("n2", "10.0.0.2", "t2", "q2"));
        let r = plain(&nodes, &by_node(pods.clone()), &own(), 1, &first.members).unwrap();
        assert_eq!(weights(&r), vec![8, 16, 32]);
        // A new Node meanwhile is weighed against the reported median.
        let mut nodes = nodes;
        nodes.push(node(3));
        let mut p = pod("n3", "10.0.0.3", "t", "p3");
        p.annotations.insert(
            annotations::REPORT.into(),
            format!(r#"{{"rdma_nics":[],"capacity_bytes":{}}}"#, 2000u64 << 30),
        );
        pods.push(p);
        let r = plain(&nodes, &by_node(pods), &own(), 1, &first.members).unwrap();
        assert_eq!(weights(&r), vec![8, 16, 32]);
        assert_eq!(r.members[&node(3).uid].shares.get(), 32);
        // An invalid annotation keeps that member's weight without holding
        // the others back.
        let mut nodes: Vec<_> = (0..3).map(node).collect();
        nodes[2]
            .annotations
            .insert(annotations::SHARES.into(), "x".into());
        let pods = (0..3u64)
            .map(|i| {
                let mut p = pod(
                    &format!("n{i}"),
                    &format!("10.0.0.{i}"),
                    "t",
                    &format!("p{i}"),
                );
                p.annotations.insert(
                    annotations::REPORT.into(),
                    format!(
                        r#"{{"rdma_nics":[],"capacity_bytes":{}}}"#,
                        (500u64 << (3 * i)) << 30
                    ),
                );
                p
            })
            .collect();
        let r = plain(&nodes, &by_node(pods), &own(), 1, &first.members).unwrap();
        assert_eq!(weights(&r), vec![16, 64, 32]);
    }
}
