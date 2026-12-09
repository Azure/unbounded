//! One primary reconcile pass, lifted from `primary::reconcile` and
//! `primary::update_discovery`.
//!
//! [`plan_pass`] turns typed observations (inventory, live seats, the
//! committed record, the previous image) into the next record, the prepared
//! image, the desired seat count, and whether a commit is needed.
//! [`discovery`] computes the primary Lease annotations and the ready seats.
//! Production performs the reads, the CAS write, and the Lease and webhook
//! writes around these calls.

use crate::{
    DiscoveredEndpoint, SeatPolicy, annotations,
    entropy::Entropy,
    limits, pki,
    primary::{WebhookSeat, seat_ready, webhook_ips},
    rules::{
        catalog::{self, CacheInfo},
        election::{self, LeaseObservation, Observer},
        keyring::{self, Offer, Policy},
        members::{self, NodeInfo, Ownership, PodInfo},
        pools,
        publication::{self, Image, Record},
        state::{self, StateError, StateRecord, Writer},
    },
    seat::encode_endpoints,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

/// Observed cluster objects, compact.
#[derive(Default)]
pub struct Inventory {
    pub nodes: BTreeMap<String, NodeInfo>,
    /// By Pod UID.
    pub pods: BTreeMap<String, PodInfo>,
    /// By ClusterCache UID.
    pub caches: BTreeMap<String, CacheInfo>,
    /// ClusterCaches listed at least once, or the CRD is absent.
    pub caches_synced: bool,
    pub nodes_synced: bool,
    pub pods_synced: bool,
}

impl Inventory {
    /// Every collection listed at least once.
    pub fn synced(&self) -> bool {
        self.nodes_synced && self.pods_synced && self.caches_synced
    }
}

/// Inputs of one pass.
pub struct PassInputs<'a> {
    pub cluster: &'a str,
    pub pod_uid: &'a str,
    pub seats: SeatPolicy,
    pub peer_port: u16,
    pub page_size: racer_wire::object::PageSize,
    pub policy: &'a Policy,
    pub inventory: &'a Inventory,
    /// Nodes, Pods, and ClusterCaches were all synced when the pass began
    /// (production samples [`Inventory::synced`] before its API reads).
    pub synced: bool,
    pub ownership: &'a Ownership,
    /// Committed record just read, if any.
    pub current: Option<&'a StateRecord>,
    /// Image this process holds, if any.
    pub previous_image: Option<&'a Image>,
    /// Live seats by index.
    pub live: &'a BTreeMap<usize, LeaseObservation>,
    /// Seats whose Lease could not be read this pass. While any is unread,
    /// `live` may miss a live seat, so keyring roots are not evicted.
    pub unread: &'a BTreeSet<usize>,
    pub writer: &'a Writer,
    /// Wall clock, Unix seconds.
    pub wall_unix: u64,
    /// Wall time (Unix seconds) at which this primary last committed a new
    /// membership version, if it has. New members join at most once per
    /// [`JOIN_HOLD_SECS`] after that.
    pub membership_changed_unix: Option<u64>,
}

/// Shortest join hold-down: after a membership version change, new members
/// wait at least this long, so a storm of joining Pods costs one version per
/// hold. Removals are not held. See [`join_hold_secs`].
pub const JOIN_HOLD_SECS: u64 = 10;

/// Longest join hold-down.
pub const MAX_JOIN_HOLD_SECS: u64 = 60;

/// Join hold-down for a cluster of `members` (the larger of the membership
/// and the Nodes with an eligible Pod): one second per thousand, within
/// [`JOIN_HOLD_SECS`] and [`MAX_JOIN_HOLD_SECS`]. Full-image replies to
/// clients two versions behind cost the square of the membership, so the
/// hold grows with it to keep clients within one version.
pub fn join_hold_secs(members: usize) -> u64 {
    (members as u64 / 1000).clamp(JOIN_HOLD_SECS, MAX_JOIN_HOLD_SECS)
}

/// Output of one pass.
pub struct PassPlan {
    /// Committed record, or a fresh one stamped for a first write.
    pub base: StateRecord,
    /// The record to commit when [`PassPlan::changed`].
    pub next: StateRecord,
    /// Image for `next`, when the observation was complete.
    pub image: Option<Image>,
    pub desired: usize,
    pub eligible: usize,
    pub changed: bool,
    /// Root offers refused because offered roots fill every keyring root slot,
    /// or because eviction waits for every seat Lease to be read.
    pub refused_roots: usize,
    /// Unoffered roots evicted to admit offers when the root slots were full.
    pub evicted_roots: usize,
    /// Names of ClusterCaches left out for an invalid `spec.nodeSelector` or
    /// a node pool larger than a full mesh allows.
    pub rejected_caches: Vec<String>,
    /// Page size published; differs from [`PassInputs::page_size`] when the
    /// cluster was created with another size.
    pub page_size: racer_wire::object::PageSize,
}

fn record_of(r: Option<&StateRecord>) -> Record {
    r.map(|r| Record {
        sequence: r.sequence,
        membership_version: r.membership_version,
        content_hash: r.content_hash.clone(),
        membership_hash: r.membership_hash.clone(),
    })
    .unwrap_or_default()
}

/// Root offers from live seats.
pub fn offers(live: &BTreeMap<usize, LeaseObservation>) -> Vec<Offer> {
    live.iter()
        .filter_map(|(i, o)| {
            Some(Offer {
                der: STANDARD
                    .decode(o.annotations.get(annotations::ISSUER_CERTIFICATE)?)
                    .ok()?,
                seat: *i as u8,
                holder: o.annotations.get(annotations::HOLDER_UID)?.clone(),
            })
        })
        .collect()
}

/// Plan one pass. Errors are the same `StateError`s production returns:
/// `TooLarge` for transient or size failures, which skip the pass.
pub fn plan_pass(i: &PassInputs<'_>, rng: &mut dyn Entropy) -> Result<PassPlan, StateError> {
    let cluster = i.cluster;
    let previous_record = record_of(i.current);
    let previous_image = i.previous_image.filter(|im| im.record == previous_record);
    let history = previous_image
        .map(|im| publication::history(&im.publication))
        .unwrap_or_default();

    let inv = i.inventory;
    let pods: Vec<PodInfo> = inv.pods.values().cloned().collect();
    let mut by_node: BTreeMap<String, Vec<PodInfo>> = BTreeMap::new();
    for p in &pods {
        by_node
            .entry(p.node_name.clone())
            .or_default()
            .push(p.clone());
    }
    let nodes: Vec<NodeInfo> = inv.nodes.values().cloned().collect();
    // Sized by the eligible Pods too: during a cold start the membership is
    // small but the cluster, and so the cost of each version, is not.
    let eligible = members::eligible_nodes(&pods, i.ownership);
    let hold_secs = join_hold_secs(history.len().max(eligible));
    let joins = members::Joins {
        require_report: true,
        hold: !history.is_empty()
            && i.membership_changed_unix
                .is_some_and(|t| i.wall_unix < t.saturating_add(hold_secs)),
    };
    let members = members::reconcile(
        &nodes,
        &by_node,
        i.ownership,
        i.peer_port,
        &history,
        Some(i.wall_unix),
        joins,
    )
    .map_err(|_| StateError::TooLarge);
    let catalog_input: Vec<CacheInfo> = inv.caches.values().cloned().collect();
    let durable = i.current.map(|c| c.keyring.clone()).unwrap_or_default();
    // The catalog is unknown until the ClusterCache watch synced, or when it
    // fails to build or admit and no image of the committed record exists.
    // Unknown is not empty: it must neither publish an empty catalog nor
    // drop cache keys.
    let built = inv
        .caches_synced
        .then(|| catalog::build(&catalog_input).ok())
        .flatten();
    let mut rejected_caches = built
        .as_ref()
        .map(|c| c.rejected.clone())
        .unwrap_or_default();
    // Selectors of caches that admission dropped are not needed: only pools
    // of admitted caches are published.
    // Size admission for the keys caches hold now: retention only shrinks
    // on the next activation.
    let retained = i.policy.retained().max(durable.readable_page_keys());
    let admitted = built.and_then(|c| {
        keyring::admit_catalog(&c.caches, &durable, retained)
            .inspect_err(|e| eprintln!("racer: cache catalog admission failed: {e:?}"))
            .ok()
            .map(|caches| (caches, c.selectors))
    });
    let page_size = effective_page_size(i);
    let catalog: Option<Vec<_>> = admitted
        .as_ref()
        .map(|(caches, _)| caches.clone())
        .or_else(|| previous_image.map(|im| im.publication.caches.clone()));
    let plan = keyring::plan_unread(
        i.policy,
        &durable,
        catalog.as_deref(),
        &offers(i.live),
        i.unread,
        i.wall_unix,
        rng,
    )
    .map_err(|_| StateError::TooLarge)?;

    // Without a full observation, keep the committed publication.
    let (member_count, prepared) = match (&members, i.synced, &catalog) {
        (Ok(m), true, Some(catalog)) => {
            // With a known catalog, evaluate selectors against member Node
            // labels. Otherwise keep the committed pools for current members.
            let mut catalog = catalog.clone();
            let plans = match &admitted {
                Some((caches, selectors)) => {
                    let labels: BTreeMap<&str, &BTreeMap<String, String>> = inv
                        .nodes
                        .values()
                        .map(|n| (n.uid.as_str(), &n.labels))
                        .collect();
                    let empty = BTreeMap::new();
                    let plans = pools::plan(
                        caches,
                        selectors,
                        m.members.keys().map(|uid| {
                            (
                                uid.as_str(),
                                labels.get(uid.as_str()).copied().unwrap_or(&empty),
                            )
                        }),
                    );
                    // Every pool is a full mesh of at most 256 members. A
                    // larger pool's caches are left out, never truncated.
                    let (plans, oversized) = pools::cap(plans, m.members.len());
                    for cache in oversized.iter().flat_map(|p| &p.caches) {
                        if let Some(index) = catalog.iter().position(|c| &c.id == cache) {
                            rejected_caches.push(catalog.remove(index).name);
                        }
                    }
                    rejected_caches.sort();
                    plans
                }
                None => previous_image
                    .map(|im| pools::from_publication(&im.publication))
                    .unwrap_or_default(),
            };
            let p = publication::prepare(
                &previous_record,
                cluster,
                m.members.values().cloned(),
                catalog,
                &plans,
                page_size,
            )
            .map_err(|_| StateError::TooLarge)?;
            // Held joiners count: seats must not shrink while they wait.
            (m.members.len() + m.pending, Some(p))
        }
        _ => (
            i.previous_image
                .map_or(0, |im| im.publication.members.len()),
            None,
        ),
    };
    let desired = election::desired_seats(
        i.seats,
        member_count,
        eligible.max(i.live.len()),
        i.current.map_or(0, |c| usize::from(c.desired_seats)),
    );
    let term_changed = i.current.is_none_or(|c| c.term != *i.writer.term());
    let base = i.current.cloned().unwrap_or_else(|| StateRecord {
        version: state::VERSION,
        cluster: cluster.into(),
        ..Default::default()
    });
    let mut next = i
        .writer
        .stamp(base.clone(), cluster, i.pod_uid, i.wall_unix);
    next.keyring = plan.durable;
    next.desired_seats = desired as u8;
    if let Some(p) = &prepared {
        next.sequence = p.record.sequence;
        next.membership_version = p.record.membership_version;
        next.content_hash = p.record.content_hash.clone();
        next.membership_hash = p.record.membership_hash.clone();
        next.publication_bytes = p.encoded.len() as u64;
        next.page_bytes = p.publication.page_size.get();
    }
    let changed = term_changed
        || plan.changed
        || next.page_bytes != base.page_bytes
        || next.desired_seats != base.desired_seats
        || next.sequence != base.sequence
        || next.membership_version != base.membership_version;
    // An unchanged record keeps the previous image and its delta from the
    // version before; rebuilding it against itself would drop the delta.
    let image = prepared.map(|p| match i.previous_image {
        Some(prev) if prev.record == p.record => prev.clone(),
        _ => Image::new(p.record, p.publication, p.encoded, i.previous_image),
    });
    Ok(PassPlan {
        base,
        next,
        image,
        desired,
        eligible,
        changed,
        refused_roots: plan.refused_roots,
        evicted_roots: plan.evicted_roots,
        rejected_caches,
        page_size,
    })
}

/// Page size to publish: the committed one, else the one in the image this
/// process holds (records written before the size was recorded), else
/// `RACER_PAGE_BYTES` for a cluster's first publication. Running nodes
/// refuse a publication that changes the size, so a primary whose setting
/// differs keeps publishing the established size.
fn effective_page_size(i: &PassInputs<'_>) -> racer_wire::object::PageSize {
    i.current
        .and_then(|c| racer_wire::object::PageSize::from_wire(c.page_bytes).ok())
        .or_else(|| i.previous_image.map(|im| im.publication.page_size))
        .unwrap_or(i.page_size)
}

/// Primary Lease discovery annotations and ready seats.
#[derive(Debug)]
pub struct Discovery {
    /// Annotation values the primary Lease should carry.
    pub extra: BTreeMap<&'static str, Option<String>>,
    /// Ready seat indexes, ascending.
    pub ready: Vec<usize>,
    pub endpoints: Vec<DiscoveredEndpoint>,
    pub webhooks: Vec<WebhookSeat>,
}

/// Compute discovery for the committed `sequence`. `previous` is the
/// replaced sequence still accepted during the ready floor grace.
pub fn discovery(
    live: &BTreeMap<usize, LeaseObservation>,
    desired: usize,
    eligible: usize,
    sequence: Option<u64>,
    previous: Option<u64>,
) -> Discovery {
    let width = desired.max(live.keys().next_back().map_or(0, |i| i + 1));
    let nodes: Vec<String> = (0..width)
        .map(|i| {
            live.get(&i)
                .and_then(|o| o.annotations.get(annotations::HOLDER_NODE).cloned())
                .unwrap_or_default()
        })
        .collect();
    let ready: Vec<(usize, &LeaseObservation)> = live
        .iter()
        .filter(|(_, o)| {
            seat_ready(
                o.annotations.get(annotations::READY).map(String::as_str),
                sequence,
                previous,
            )
        })
        .map(|(i, o)| (*i, o))
        .collect();
    let endpoints: Vec<DiscoveredEndpoint> = ready
        .iter()
        .filter_map(|(i, o)| {
            let cert = STANDARD
                .decode(o.annotations.get(annotations::SERVING_CERTIFICATE)?)
                .ok()?;
            Some(DiscoveredEndpoint {
                url: o.annotations.get(annotations::ENDPOINT)?.clone(),
                generation: format!(
                    "{i}-{}-{}",
                    o.spec.transitions,
                    &pki::fingerprint(&cert)[..16]
                ),
                certificate: cert,
            })
        })
        .collect();
    let mut extra = BTreeMap::new();
    extra.insert(annotations::SEATS, Some(desired.to_string()));
    extra.insert(
        annotations::SEAT_NODES,
        Some(serde_json::to_string(&nodes).unwrap_or_default()),
    );
    extra.insert(
        annotations::CLAIM_WINDOW,
        Some((eligible as u64 / 50).clamp(10, 600).to_string()),
    );
    extra.insert(annotations::ENDPOINTS, Some(encode_endpoints(&endpoints)));
    // Wakes seat followers on a commit (they watch this Lease).
    extra.insert(annotations::SEQUENCE, sequence.map(|s| s.to_string()));
    let webhooks: Vec<WebhookSeat> = ready
        .iter()
        .filter_map(|(_, o)| {
            let url = o.annotations.get(annotations::ENDPOINT)?;
            let ip = url
                .strip_prefix("https://")?
                .parse::<core::net::SocketAddr>()
                .ok()?
                .ip();
            Some(WebhookSeat {
                pod: o.spec.holder.clone()?,
                uid: o.annotations.get(annotations::HOLDER_UID)?.clone(),
                ips: webhook_ips(o.annotations.get(annotations::WEBHOOK_ADDRESSES), ip),
                ca: STANDARD
                    .decode(o.annotations.get(annotations::WEBHOOK_CERTIFICATE)?)
                    .ok()?,
            })
        })
        .collect();
    Discovery {
        extra,
        ready: ready.iter().map(|(i, _)| *i).collect(),
        endpoints,
        webhooks,
    }
}

/// Primary Lease contention state of one seat holder (`primary::contend`).
#[derive(Default)]
pub struct Contend {
    observer: Observer,
}

impl Contend {
    /// Record a read of the primary Lease and decide whether to claim it.
    pub fn observe(&mut self, obs: &LeaseObservation, now: Instant, holds_seat: bool) -> bool {
        self.observer.observe(obs, now);
        election::may_claim_primary(holds_seat, self.observer.expired(obs, now))
    }

    /// A term this Pod led ended; forget its observation so the next read
    /// starts a fresh expiry clock.
    pub fn term_ended(&mut self) {
        self.observer.forget(crate::annotations::PRIMARY_LEASE);
    }

    /// Delay before the next read.
    pub fn wait(rng: &mut dyn Entropy) -> Duration {
        // Failed entropy leaves zeros: no jitter.
        let mut b = [0u8; 2];
        let _ = rng.fill(&mut b);
        limits::LEASE_RENEW + Duration::from_millis(u64::from(u16::from_ne_bytes(b)) % 3000)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{entropy::Failing, rules::state::Term};
    use racer_core::rng::SplitMix64;
    use serde_json::json;

    const C: &str = "c1c1c1c1-0000-4000-8000-000000000001";
    const NOW: u64 = 1_800_000_000;

    fn ownership() -> Ownership {
        Ownership {
            namespace: "racer-system".into(),
            daemonset: "racer".into(),
            uid: "ds-uid".into(),
            service_account: "racer".into(),
        }
    }

    fn inventory(n: usize) -> Inventory {
        let mut inv = Inventory {
            nodes_synced: true,
            pods_synced: true,
            caches_synced: true,
            ..Default::default()
        };
        for i in 0..n {
            let node = NodeInfo::from_json(&json!({
                "metadata": {"name": format!("n{i}"), "uid": format!("{i:08x}-0000-4000-8000-000000000000")},
                "status": {"addresses": [{"type": "InternalIP", "address": format!("10.0.{}.{}", i / 250, i % 250 + 1)}]}
            }));
            inv.nodes.insert(node.name.clone(), node);
            let pod = PodInfo::from_json(&json!({
                "metadata": {
                    "name": format!("p{i}"), "namespace": "racer-system",
                    "uid": format!("{i:08x}-1111-4000-8000-000000000000"),
                    "annotations": {"racer.unbounded-cloud.io/report": "{\"shares\":1,\"rdma_nics\":[]}"},
                    "ownerReferences": [{"apiVersion": "apps/v1", "kind": "DaemonSet", "name": "racer", "uid": "ds-uid", "controller": true}]
                },
                "spec": {"nodeName": format!("n{i}"), "serviceAccountName": "racer"},
                "status": {"phase": "Running", "podIP": format!("10.1.{}.{}", i / 250, i % 250 + 1),
                    "conditions": [{"type": "Ready", "status": "True"}]}
            }));
            inv.pods.insert(format!("{i}"), pod);
        }
        inv
    }

    fn writer() -> Writer {
        Writer::new(Term {
            lease_uid: "lease".into(),
            transitions: 1,
            holder: "p0/00".into(),
        })
    }

    /// One pass over `inv` with no live seats, after `prev` (committed
    /// record and image) and a membership change at `changed`.
    fn pass(
        inv: &Inventory,
        prev: Option<(&StateRecord, &Image)>,
        changed: Option<u64>,
        rng: &mut dyn Entropy,
    ) -> Result<PassPlan, StateError> {
        pass_sized(
            inv,
            prev.map(|p| p.0),
            prev.map(|p| p.1),
            changed,
            racer_wire::object::PageSize::DEFAULT,
            rng,
        )
    }

    fn pass_sized(
        inv: &Inventory,
        current: Option<&StateRecord>,
        image: Option<&Image>,
        changed: Option<u64>,
        page_size: racer_wire::object::PageSize,
        rng: &mut dyn Entropy,
    ) -> Result<PassPlan, StateError> {
        let (own, live, w) = (ownership(), BTreeMap::new(), writer());
        let policy = Policy::from(crate::Rotation::default());
        plan_pass(
            &PassInputs {
                cluster: C,
                pod_uid: "pod-uid",
                seats: SeatPolicy::Auto,
                peer_port: 8082,
                page_size,
                policy: &policy,
                inventory: inv,
                synced: inv.synced(),
                ownership: &own,
                current,
                previous_image: image,
                live: &live,
                unread: &BTreeSet::new(),
                writer: &w,
                wall_unix: NOW,
                membership_changed_unix: changed,
            },
            rng,
        )
    }

    fn seeded(inv: &Inventory, prev: Option<(&StateRecord, &Image)>, seed: u64) -> PassPlan {
        pass(inv, prev, None, &mut SplitMix64::new(seed)).unwrap()
    }

    fn members(p: PassPlan) -> usize {
        p.image.unwrap().publication.members.len()
    }

    fn report(inv: &mut Inventory, pod: &str) {
        inv.pods.get_mut(pod).unwrap().annotations.insert(
            annotations::REPORT.into(),
            r#"{"shares":1,"rdma_nics":[]}"#.into(),
        );
    }

    /// Pods that have not reported (not serving yet) wait, but still size
    /// the seats; reporting admits them.
    #[test]
    fn unreported_pods_wait_but_size_seats() {
        let mut inv = inventory(40);
        for p in inv.pods.values_mut() {
            p.annotations.clear();
        }
        let p = seeded(&inv, None, 1);
        let image = p.image.expect("image");
        // Bootstrap: an empty membership is published.
        assert!(image.publication.members.is_empty());
        let all = seeded(&inventory(40), None, 1);
        assert_eq!(p.desired, all.desired);
        // One Pod reports: it joins at once (empty history, no hold).
        report(&mut inv, "0");
        let p2 = seeded(&inv, Some((&p.next, &image)), 2);
        assert_eq!(p2.desired, all.desired);
        assert_eq!(members(p2), 1);
    }

    /// The first publication takes `RACER_PAGE_BYTES`; the size is recorded
    /// and later primaries with another setting keep publishing it, with or
    /// without an image of the committed publication.
    #[test]
    fn page_size_is_fixed_by_the_first_publication() {
        use racer_wire::object::PageSize;
        let inv = inventory(3);
        let small = PageSize::new(1 << 20).unwrap();
        let rng = &mut SplitMix64::new(1);
        let first = pass_sized(&inv, None, None, None, small, rng).unwrap();
        assert_eq!(first.page_size, small);
        assert_eq!(first.next.page_bytes, 1 << 20);
        let image = first.image.unwrap();
        assert_eq!(image.publication.page_size, small);
        // A failover primary with another setting and no image.
        let other =
            pass_sized(&inv, Some(&first.next), None, None, PageSize::DEFAULT, rng).unwrap();
        assert_eq!(other.page_size, small);
        assert_eq!(other.next.page_bytes, 1 << 20);
        let im = other.image.unwrap();
        assert_eq!(im.publication.page_size, small);
        assert_eq!(im.record.sequence, first.next.sequence, "content unchanged");
        // A record from before the size was recorded falls back to the image.
        let mut legacy = first.next.clone();
        legacy.page_bytes = 0;
        let p = pass_sized(
            &inv,
            Some(&legacy),
            Some(&image),
            None,
            PageSize::DEFAULT,
            rng,
        )
        .unwrap();
        assert_eq!(p.page_size, small);
        assert!(p.changed, "the size gets recorded");
        assert_eq!(p.next.page_bytes, 1 << 20);
    }

    #[test]
    fn join_hold_grows_with_the_membership() {
        assert_eq!(join_hold_secs(0), JOIN_HOLD_SECS);
        assert_eq!(join_hold_secs(10_999), JOIN_HOLD_SECS);
        assert_eq!(join_hold_secs(25_000), 25);
        assert_eq!(join_hold_secs(50_000), 50);
        assert_eq!(join_hold_secs(usize::MAX), MAX_JOIN_HOLD_SECS);
    }

    /// A cold start: few members, many eligible Pods. The hold is sized by
    /// the cluster, not by the small membership.
    #[test]
    fn join_hold_is_sized_by_eligible_pods() {
        let mut inv = inventory(11_000);
        for (k, p) in inv.pods.iter_mut() {
            if k.parse::<usize>().unwrap() >= 4 {
                p.annotations.clear();
            }
        }
        let first = seeded(&inv, None, 1);
        let (committed, image) = (first.next, first.image.unwrap());
        assert_eq!(image.publication.members.len(), 4);
        report(&mut inv, "4");
        let at = |since: u64| {
            let prev = Some((&committed, &image));
            members(pass(&inv, prev, Some(NOW - since), &mut SplitMix64::new(2)).unwrap())
        };
        assert_eq!(join_hold_secs(11_000), 11);
        assert_eq!(at(JOIN_HOLD_SECS), 4, "held for 11 s, not 10");
        assert_eq!(at(11), 5);
    }

    /// New members are batched: within the hold after a membership change
    /// they wait; afterwards they join. Removals are never held.
    #[test]
    fn join_hold_batches_new_members() {
        let first = seeded(&inventory(4), None, 1);
        let (committed, image) = (first.next, first.image.unwrap());
        let prev = Some((&committed, &image));
        let at = |n: usize, changed: Option<u64>| {
            pass(&inventory(n), prev, changed, &mut SplitMix64::new(2)).unwrap()
        };
        let held = at(6, Some(NOW - JOIN_HOLD_SECS + 1));
        assert!(!held.changed, "joins wait inside the hold");
        let held_image = held.image.unwrap();
        assert_eq!(held_image.publication.members.len(), 4);
        assert_eq!(
            held_image.record.membership_version,
            committed.membership_version
        );
        let open = at(6, Some(NOW - JOIN_HOLD_SECS));
        assert!(open.changed);
        assert_eq!(members(open), 6);
        // A new primary (no change recorded) does not hold.
        assert_eq!(members(at(6, None)), 6);
        assert_eq!(members(at(3, Some(NOW))), 3);
    }

    #[test]
    fn first_pass_commits_then_settles() {
        let inv = inventory(4);
        let p = seeded(&inv, None, 1);
        assert!(p.changed);
        assert_eq!((p.desired, p.eligible), (2, 4));
        let image = p.image.expect("complete observation builds an image");
        assert_eq!(image.record.sequence, p.next.sequence);
        assert_eq!(image.publication.members.len(), 4);
        // Same observation over the committed record: nothing to write.
        let committed = p.next;
        let p2 = seeded(&inv, Some((&committed, &image)), 2);
        assert!(!p2.changed);
        assert_eq!(p2.next.sequence, committed.sequence);
        // A new Node bumps the sequence and membership.
        let more = inventory(5);
        let p3 = seeded(&more, Some((&committed, &image)), 3);
        assert!(p3.changed);
        assert_eq!(p3.next.sequence, committed.sequence + 1);
        assert_eq!(p3.next.membership_version, committed.membership_version + 1);
        let image3 = p3.image.unwrap();
        assert!(image3.delta.is_some());
        // A later pass with nothing new keeps that image and its delta, so
        // clients one version behind still get a delta.
        let p4 = seeded(&more, Some((&p3.next, &image3)), 4);
        assert!(!p4.changed);
        let image4 = p4.image.expect("complete observation keeps an image");
        assert_eq!(image4.record, image3.record);
        assert_eq!(
            image4.delta.as_ref().map(|(s, h, _)| (*s, h.clone())),
            image3.delta.as_ref().map(|(s, h, _)| (*s, h.clone()))
        );
        assert!(std::sync::Arc::ptr_eq(&image4.encoded, &image3.encoded));
    }

    fn add_cache(inv: &mut Inventory, n: u8, spec: serde_json::Value) {
        let uid = format!("{n:08x}-2222-4000-8000-000000000000");
        inv.caches.insert(
            uid.clone(),
            CacheInfo::from_json(&json!({
                "metadata": {"name": format!("c{n}"), "uid": uid},
                "spec": spec
            })),
        );
    }

    fn label(inv: &mut Inventory, node: usize, key: &str, value: &str) {
        inv.nodes
            .get_mut(&format!("n{node}"))
            .unwrap()
            .labels
            .insert(key.into(), value.into());
    }

    fn pools_of(p: &PassPlan) -> Vec<racer_wire::control::Pool> {
        p.image.as_ref().unwrap().publication.pools.clone()
    }

    /// A pool over the full mesh limit leaves its caches out of the
    /// publication: here the default pool of 300 members. A selector pool
    /// within the limit is still published.
    #[test]
    fn caches_of_pools_over_the_limit_are_left_out() {
        let mut inv = inventory(300);
        add_cache(
            &mut inv,
            1,
            json!({"nodeSelector": {"matchLabels": {"gpu": "yes"}}}),
        );
        add_cache(&mut inv, 2, json!({}));
        for node in 0..10 {
            label(&mut inv, node, "gpu", "yes");
        }
        let p = seeded(&inv, None, 1);
        assert_eq!(p.rejected_caches, ["c2"]);
        let image = p.image.clone().unwrap();
        let names: Vec<_> = image
            .publication
            .caches
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(names, ["c1"]);
        let pools = pools_of(&p);
        assert_eq!(pools.len(), 1);
        assert_eq!(pools[0].members.as_ref().map(Vec::len), Some(10));
    }

    #[test]
    fn selector_pools_follow_node_labels() {
        let mut inv = inventory(4);
        let gpu = json!({"matchLabels": {"gpu": "yes"}});
        add_cache(&mut inv, 1, json!({"nodeSelector": gpu.clone()}));
        add_cache(&mut inv, 2, json!({"priority": 900}));
        add_cache(
            &mut inv,
            3,
            json!({"nodeSelector": {"matchExpressions": [{"key": "gpu", "operator": "In"}]}}),
        );
        add_cache(&mut inv, 4, json!({"priority": 7, "nodeSelector": gpu}));
        label(&mut inv, 1, "gpu", "yes");
        label(&mut inv, 3, "gpu", "yes");
        let p = seeded(&inv, None, 1);
        assert_eq!(p.rejected_caches, ["c3"]);
        let image = p.image.clone().unwrap();
        // The invalid cache is out; the others are published.
        let names: Vec<_> = image
            .publication
            .caches
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(names, ["c1", "c2", "c4"]);
        let pools = pools_of(&p);
        assert_eq!(pools.len(), 2);
        let default = pools.iter().find(|p| p.id.is_default()).unwrap();
        assert_eq!((default.rank, default.members.clone()), (900, None));
        let sel = pools.iter().find(|p| !p.id.is_default()).unwrap();
        assert_eq!(
            sel.rank,
            (1 << 32) | u64::from(racer_wire::control::DEFAULT_PRIORITY)
        );
        assert_eq!(sel.members, Some(vec![1, 3]));
        assert_eq!(sel.caches.len(), 2);

        // Another primary with other entropy publishes the same bytes.
        let other = seeded(&inv, None, 99);
        assert_eq!(
            other.image.as_ref().unwrap().encoded,
            image.encoded,
            "publication is deterministic"
        );

        // Same labels: nothing to commit.
        let committed = p.next.clone();
        let same = seeded(&inv, Some((&committed, &image)), 2);
        assert!(!same.changed);

        // A label change moves a Node into the pool: new membership version.
        label(&mut inv, 0, "gpu", "yes");
        let moved = seeded(&inv, Some((&committed, &image)), 3);
        assert!(moved.changed);
        assert_eq!(
            moved.next.membership_version,
            committed.membership_version + 1
        );
        let sel = pools_of(&moved)
            .into_iter()
            .find(|p| !p.id.is_default())
            .unwrap();
        assert_eq!(sel.members, Some(vec![0, 1, 3]));

        // Removing the label moves it out again.
        inv.nodes.get_mut("n3").unwrap().labels.clear();
        let image2 = moved.image.clone().unwrap();
        let out = seeded(&inv, Some((&moved.next, &image2)), 4);
        let sel = pools_of(&out)
            .into_iter()
            .find(|p| !p.id.is_default())
            .unwrap();
        assert_eq!(sel.members, Some(vec![0, 1]));
        assert_eq!(
            out.next.membership_version,
            moved.next.membership_version + 1
        );
    }

    #[test]
    fn unknown_catalog_keeps_committed_pools() {
        let mut inv = inventory(3);
        add_cache(
            &mut inv,
            1,
            json!({"nodeSelector": {"matchLabels": {"gpu": "yes"}}}),
        );
        label(&mut inv, 2, "gpu", "yes");
        let p = seeded(&inv, None, 1);
        let image = p.image.clone().unwrap();
        // A duplicate cache name fails the whole catalog build.
        let mut broken = inventory(3);
        label(&mut broken, 2, "gpu", "yes");
        broken.caches = inv.caches.clone();
        let dup = broken.caches.values().next().unwrap().clone();
        broken.caches.insert(
            "x".into(),
            CacheInfo {
                uid: "99999999-2222-4000-8000-000000000000".into(),
                ..dup
            },
        );
        let kept = seeded(&broken, Some((&p.next, &image)), 2);
        assert!(!kept.changed);
        assert_eq!(pools_of(&kept), image.publication.pools);
    }

    #[test]
    fn incomplete_observation_keeps_publication() {
        let mut inv = inventory(2);
        inv.pods_synced = false;
        let p = pass(&inv, None, None, &mut Failing).unwrap();
        assert!(p.image.is_none());
        assert_eq!(p.next.sequence, 0);
        // Term change alone still needs a commit.
        assert!(p.changed);
    }

    #[test]
    fn entropy_failure_skips_pass_when_keys_are_needed() {
        let mut inv = inventory(1);
        inv.caches.insert(
            "c".into(),
            CacheInfo::from_json(&json!({
                "metadata": {"name": "c", "uid": "11111111-1111-4111-8111-111111111111"},
                "spec": {}
            })),
        );
        // A cache that fails to build is simply not in the catalog; when it
        // builds, keys need entropy and a failing source skips the pass.
        if let Ok(p) = pass(&inv, None, None, &mut Failing) {
            assert!(p.next.keyring.keys.is_empty());
        }
    }

    fn seat(i: usize, node: &str, ready: Option<&str>) -> LeaseObservation {
        let mut a = BTreeMap::from([
            (annotations::HOLDER_NODE.to_owned(), node.to_owned()),
            (annotations::HOLDER_UID.to_owned(), format!("uid{i}")),
            (
                annotations::ENDPOINT.to_owned(),
                format!("https://10.0.0.{}:8443", i + 1),
            ),
            (
                annotations::SERVING_CERTIFICATE.to_owned(),
                STANDARD.encode([i as u8; 8]),
            ),
            (
                annotations::WEBHOOK_CERTIFICATE.to_owned(),
                STANDARD.encode([i as u8; 4]),
            ),
        ]);
        if let Some(r) = ready {
            a.insert(annotations::READY.to_owned(), r.to_owned());
        }
        LeaseObservation {
            name: annotations::seat_lease(i),
            spec: election::LeaseSpec {
                holder: Some(format!("p{i}")),
                transitions: 2,
                ..Default::default()
            },
            annotations: a,
            ..Default::default()
        }
    }

    #[test]
    fn discovery_lists_ready_seats_and_vacancies() {
        let live = BTreeMap::from([
            (0, seat(0, "n0", Some("5"))),
            (2, seat(2, "n2", Some("4"))),
            (4, seat(4, "n4", None)),
        ]);
        let d = discovery(&live, 3, 1000, Some(5), None);
        assert_eq!(d.ready, vec![0]);
        assert_eq!(d.endpoints.len(), 1);
        assert_eq!(d.webhooks.len(), 1);
        assert_eq!(d.extra[annotations::SEATS].as_deref(), Some("3"));
        assert_eq!(
            d.extra[annotations::SEAT_NODES].as_deref(),
            Some(r#"["n0","","n2","","n4"]"#)
        );
        assert_eq!(d.extra[annotations::CLAIM_WINDOW].as_deref(), Some("20"));
        // The committed sequence, so a commit rewrites the Lease and wakes
        // the seat followers watching it.
        assert_eq!(d.extra[annotations::SEQUENCE].as_deref(), Some("5"));
        let d = discovery(&live, 3, 1000, None, None);
        assert_eq!(d.extra[annotations::SEQUENCE], None);
        // During the ready floor grace, the replaced sequence still counts.
        let d = discovery(&live, 3, 0, Some(5), Some(4));
        assert_eq!(d.ready, vec![0, 2]);
        assert_eq!(d.extra[annotations::CLAIM_WINDOW].as_deref(), Some("10"));
    }

    fn primary(rv: &str, holder: Option<&str>) -> LeaseObservation {
        LeaseObservation {
            name: crate::annotations::PRIMARY_LEASE.into(),
            resource_version: rv.into(),
            spec: election::LeaseSpec {
                holder: holder.map(Into::into),
                duration_secs: 30,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn claims_only_vacant_or_expired_with_a_seat() {
        let t = Instant::now();
        let mut c = Contend::default();
        assert!(c.observe(&primary("1", None), t, true));
        assert!(!c.observe(&primary("1", None), t, false));
        let held = primary("2", Some("x"));
        assert!(!c.observe(&held, t, true));
        assert!(!c.observe(&held, t + Duration::from_secs(29), true));
        assert!(c.observe(&held, t + limits::LEASE_DURATION, true));
        c.term_ended();
        // Fresh clock after forgetting.
        assert!(!c.observe(&held, t + limits::LEASE_DURATION * 2, true));
    }

    #[test]
    fn wait_is_bounded() {
        assert_eq!(Contend::wait(&mut Failing), limits::LEASE_RENEW);
        for s in 0..16 {
            let w = Contend::wait(&mut SplitMix64::new(s));
            assert!(w >= limits::LEASE_RENEW && w < limits::LEASE_RENEW + Duration::from_secs(3));
        }
    }
}
