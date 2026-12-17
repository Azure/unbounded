use crate::error::Error;
use crate::error::Operation;
use crate::error::Result;
use crate::model::AttemptId;
use crate::model::ObjectId;
use crate::model::PageNumber;
use crate::model::RequestId;
use crate::telemetry::Event;
use crate::telemetry::Gauge;
use racer_core::liveness::Timing;
use racer_core::peer_health::Admit;
use racer_core::peer_health::PeerHealth;
use racer_io::deadline::Deadline;
#[cfg(test)]
use racer_wire::control::CacheId;
use racer_wire::control::MembershipVersion;
use racer_wire::control::NodeId;
use racer_wire::control::RailMapping;
use sha2::Digest;
use sha2::Sha256;
use std::cell::RefCell;
use std::num::NonZeroU32;
use std::rc::Rc;
#[cfg(test)]
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

pub use ::topology::RDMA_PEERS;
pub use ::topology::SLOT_COUNT;

// Application wire/hash schemas are independent of the topology implementation.
pub(crate) use ::topology::hash::{finish as hash_finish, named_domain as hash_domain};

/// Append an application field whose wire validation already bounds its length.
pub(crate) fn hash_bytes(hash: &mut Sha256, value: &[u8]) {
    ::topology::hash::try_bytes(hash, value).expect("validated hash field fits u32");
}

// Immutable placement, authenticated routing, and worker-local peer health.

/// Default bound on tracked peers per worker. A node links to every member of
/// its pools, at most 255 per pool.
pub const LINK_HEALTH_CAPACITY: usize = 4096;

pub use racer_core::peer_health::{Limits as PeerLimits, Outcome as PeerOutcome};

/// This worker's health of every peer it talks to: circuits, adaptive
/// concurrency limits and silence in one table (`racer_core::peer_health`).
/// Clones share the table.
#[derive(Clone)]
pub struct LinkHealth {
    shared: Rc<SharedHealth>,
}
struct SharedHealth {
    table: RefCell<PeerHealth<NodeId, crate::model::PageId>>,
    /// Worker time for every health decision.
    clock: racer_io::Clock,
    /// Where admission events go; only peer exchanges record them.
    metrics: RefCell<Option<crate::telemetry::Metrics>>,
}

/// Admitted work for one peer. Dropping it returns the admission; a probe that
/// sent traffic and did not close the circuit renews the peer's backoff.
pub struct PeerPermit {
    health: LinkHealth,
    node: NodeId,
    admit: Admit,
    /// Cleared when the work sent nothing.
    sent: std::cell::Cell<bool>,
}
impl PeerPermit {
    /// Apply evidence about the peer from this work.
    pub fn observe(&self, outcome: PeerOutcome) {
        self.health.record(match outcome {
            PeerOutcome::Verified => Some(Event::PeerVerified),
            PeerOutcome::PeerFailure => Some(Event::PeerLinkFailure),
            PeerOutcome::Answered | PeerOutcome::Neutral => None,
        });
        let now = self.health.now();
        self.health
            .shared
            .table
            .borrow_mut()
            .observe(&self.node, self.admit, outcome, now);
    }
    /// Return an admission that sent no traffic: the peer stays eligible.
    pub fn cancel(self) {
        self.sent.set(false);
    }
}
impl Drop for PeerPermit {
    fn drop(&mut self) {
        let now = self.health.now();
        let mut table = self.health.shared.table.borrow_mut();
        table.release(&self.node, self.admit, self.sent.get(), now);
        let active = table.active();
        drop(table);
        self.health.publish_active(active);
    }
}

#[cfg(test)]
impl LinkHealth {
    /// Construct independent worker-local health on `clock`.
    pub fn on(clock: racer_io::Clock) -> Self {
        Self::new(LINK_HEALTH_CAPACITY, clock)
    }
}
impl LinkHealth {
    /// Health without concurrency limits, with default silence timing.
    pub fn new(capacity: usize, clock: racer_io::Clock) -> Self {
        Self {
            shared: Rc::new(SharedHealth {
                table: RefCell::new(PeerHealth::new(
                    capacity,
                    PeerLimits::UNBOUNDED,
                    Timing {
                        hang_after: racer_core::liveness::HANG_AFTER,
                        ping_timeout: SILENCE_PING_TIMEOUT,
                    },
                )),
                clock,
                metrics: RefCell::new(None),
            }),
        }
    }
    /// Limit concurrent work per peer and in total, recording admission
    /// events to `metrics`.
    pub(crate) fn with_limits(
        self,
        limits: PeerLimits,
        metrics: crate::telemetry::Metrics,
    ) -> Self {
        self.shared.table.borrow_mut().set_limits(limits);
        *self.shared.metrics.borrow_mut() = Some(metrics);
        self
    }
    /// Silence timing: `hang_after` is half the client request timeout and
    /// `ping_timeout` the peer attempt timeout.
    pub fn with_silence(self, hang_after: Duration, ping_timeout: Duration) -> Self {
        self.set_silence(hang_after, ping_timeout);
        self
    }
    /// [`Self::with_silence`] on a shared handle; forgets every peer's silence.
    pub fn set_silence(&self, hang_after: Duration, ping_timeout: Duration) {
        self.shared.table.borrow_mut().set_timing(Timing {
            hang_after,
            ping_timeout,
        });
    }
    fn now(&self) -> Instant {
        self.shared.clock.now()
    }
    fn record(&self, event: Option<Event>) {
        if let (Some(metrics), Some(event)) = (&*self.shared.metrics.borrow(), event) {
            metrics.record(event, 1);
        }
    }
    fn publish_active(&self, active: usize) {
        if let Some(metrics) = &*self.shared.metrics.borrow() {
            metrics.set_local_gauge(Gauge::PeerExchanges, active as u64);
        }
    }
    /// Admit work for `node`, or the exclusive probe of a peer whose backoff
    /// elapsed. `Overloaded` when a limit is full; `Unavailable` while the
    /// peer's circuit is open.
    pub fn acquire(&self, node: &NodeId) -> Result<PeerPermit> {
        self.acquire_at(node, self.now())
    }
    pub fn acquire_at(&self, node: &NodeId, now: Instant) -> Result<PeerPermit> {
        let mut table = self.shared.table.borrow_mut();
        let admitted = table.acquire(node, now);
        let active = table.active();
        drop(table);
        match admitted {
            Ok(admit) => {
                self.record(Some(Event::PeerAdmissionAccepted));
                if admit.probe() {
                    self.record(Some(Event::PeerProbe));
                }
                self.publish_active(active);
                Ok(PeerPermit {
                    health: self.clone(),
                    node: node.clone(),
                    admit,
                    sent: std::cell::Cell::new(true),
                })
            }
            Err(error) => {
                self.record(Some(match error {
                    racer_core::flow::Error::Unavailable => Event::PeerCircuitRejected,
                    _ => Event::PeerAdmissionRejected,
                }));
                Err(error.into())
            }
        }
    }
    /// Application misses and credential rejection do not open circuits.
    pub async fn run<T>(
        &self,
        endpoint: &NodeId,
        operation: impl std::future::Future<Output = Result<T>>,
    ) -> Result<T> {
        let permit = self.acquire(endpoint)?;
        let result = operation.await;
        let outcome = racer_core::route::operation_link_outcome(
            result.as_ref().map(|_| ()).map_err(Error::fault),
        );
        if let Some(outcome) = outcome {
            permit.observe(outcome);
        }
        result
    }
    /// An exchange for `page` sent to `peer` at `sent` ended unanswered; see
    /// `PeerHealth::timed_out`. Returns whether a ping is wanted.
    pub fn silence_timed_out(
        &self,
        peer: &NodeId,
        page: crate::model::PageId,
        sent: Instant,
        needed: u32,
    ) -> bool {
        let now = self.now();
        self.shared
            .table
            .borrow_mut()
            .timed_out(peer, page, sent, now, needed)
    }
    /// `peer` answered an exchange: it is not hung.
    pub fn silence_answered(&self, peer: &NodeId) {
        let now = self.now();
        self.shared.table.borrow_mut().answered(peer, now);
    }
    /// `peer` itself shed an exchange for `page` (an `Overloaded` it
    /// signed): it is alive and busy; see `PeerHealth::shed`.
    pub fn silence_shed(&self, peer: &NodeId, page: crate::model::PageId) {
        let now = self.now();
        self.shared.table.borrow_mut().shed(peer, page, now);
    }
    /// At most `max` pings due now, each marked outstanding.
    pub fn due_pings(&self, now: Instant, max: usize) -> Vec<(NodeId, crate::model::PageId)> {
        self.shared.table.borrow_mut().due_pings(now, max)
    }
    /// Outcome of a ping sent for `peer`. Returns whether `peer` became silent.
    pub fn ping_outcome(&self, peer: &NodeId, answered: Option<bool>, now: Instant) -> bool {
        self.shared
            .table
            .borrow_mut()
            .ping_result(peer, answered, now)
    }
    /// What this worker last learned about `peer`'s answers (readers'
    /// visit order).
    pub fn answering(&self, peer: &NodeId) -> racer_core::read::Answering {
        use racer_core::read::Answering;
        let now = self.now();
        let table = self.shared.table.borrow();
        if table.silent(peer, now) {
            Answering::Silent
        } else if table.unanswered(peer, now) {
            Answering::Unanswered
        } else {
            Answering::Answers
        }
    }
    /// Whether `peer` is silent: requests for it fail at once.
    pub fn silent(&self, peer: &NodeId) -> bool {
        self.shared.table.borrow().silent(peer, self.now())
    }
    /// Record evidence about `neighbor` from outside admitted work.
    pub fn observe(&self, neighbor: &NodeId, outcome: PeerOutcome) -> Result<()> {
        self.observe_at(neighbor, outcome, self.now())
    }
    pub fn observe_at(&self, neighbor: &NodeId, outcome: PeerOutcome, now: Instant) -> Result<()> {
        let mut table = self.shared.table.borrow_mut();
        match outcome {
            PeerOutcome::PeerFailure => table.failure(neighbor, now).map_err(Into::into),
            PeerOutcome::Verified | PeerOutcome::Answered => {
                table.success(neighbor, now);
                Ok(())
            }
            PeerOutcome::Neutral => Ok(()),
        }
    }
    /// Routing hint only; actual sends acquire a permit.
    pub fn available(&self, neighbor: &NodeId) -> Result<bool> {
        self.available_at(neighbor, self.now())
    }
    pub fn available_at(&self, neighbor: &NodeId, now: Instant) -> Result<bool> {
        let table = self.shared.table.borrow();
        // A silent neighbor is routed around.
        Ok(table.available(neighbor, now) && !table.silent(neighbor, now))
    }
    /// Circuit state only: a ping may reach the silent neighbor it tests.
    fn circuit_available(&self, neighbor: &NodeId, now: Instant) -> bool {
        self.shared.table.borrow().available(neighbor, now)
    }
    pub fn retain_neighbors(&self, neighbors: &[NodeId]) {
        self.shared
            .table
            .borrow_mut()
            .retain(|node| neighbors.contains(node));
    }
    pub fn tracked_links(&self) -> usize {
        self.shared.table.borrow().len()
    }
    /// Consecutive failures of `node`.
    #[cfg(test)]
    pub(crate) fn failures(&self, node: &NodeId) -> u32 {
        self.shared.table.borrow().failures(node)
    }
    /// Current concurrency limit of `node`.
    #[cfg(test)]
    pub(crate) fn limit(&self, node: &NodeId) -> usize {
        self.shared.table.borrow().limit(node)
    }
    /// The retry backoff of `node` after `failures` failures.
    #[cfg(test)]
    pub(crate) fn backoff(&self, node: &NodeId, failures: u32) -> Duration {
        self.shared.table.borrow().backoff(node, failures)
    }
}
/// Default ping time bound: the default peer attempt timeout.
pub const SILENCE_PING_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) fn hash_object(hash: &mut Sha256, object: &ObjectId, page: PageNumber) {
    hash_bytes(hash, object.cache.0.as_bytes());
    hash.update(object.key.0);
    hash.update(page.0.to_be_bytes());
}

// Stable sorted node identities and immutable leased membership versions.
//
// Readiness never changes ownership. Exclusions, weights, additions, and deletions
// do. Retain bounded old snapshots until their in-flight leases are released.
// Endpoint/NIC/Site changes also advance membership version, but placement
// depends only on node IDs and shares. All inputs are controller-accepted values.

pub const MAX_MEMBERS: usize = 100_000;

#[derive(Clone, Debug)]
pub struct Member {
    pub node: NodeId,
    pub shares: NonZeroU32,
    pub peer_endpoint: String,
    pub rails: Vec<RailMapping>,
    pub site: String,
}

#[cfg(test)]
thread_local! {
    // Accessors are read once at publication; ranking uses frozen crate weights.
    static WEIGHT_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
#[cfg(test)]
pub(crate) fn scored_members() -> usize {
    WEIGHT_READS.get()
}

impl ::topology::Member for Member {
    const DOMAIN: &'static str = "racer";

    fn id(&self) -> &[u8] {
        self.node.0.as_bytes()
    }

    fn weight(&self) -> NonZeroU32 {
        #[cfg(test)]
        WEIGHT_READS.set(WEIGHT_READS.get() + 1);
        self.shares
    }
}
#[derive(Debug)]
pub struct Membership {
    pub version: MembershipVersion,
    pub(crate) inner: ::topology::Membership<Member>,
    retained_bytes: usize,
    rail_domain: Vec<racer_wire::control::RailId>,
    /// Lazily computed RDMA peer sets, one per queried position.
    pub(crate) rdma_edges: crate::rdma::RdmaEdges,
    /// Published pools, in publication order.
    pools: Vec<PoolView>,
    /// Which entry of `pools` each published cache uses.
    cache_pools: std::collections::HashMap<racer_wire::control::CacheId, usize>,
}

/// One published pool as placement sees it.
#[derive(Debug)]
struct PoolView {
    id: Box<[u8]>,
    /// The pool's members alone, without a mesh, for placement. `None` means
    /// every member: placement then uses the full membership.
    placement: Option<::topology::Membership<Member>>,
}

/// The pool a cache uses: who owns its pages.
#[derive(Clone, Copy)]
pub(crate) struct CachePool<'a> {
    /// Placement membership: positions index its own members.
    pub(crate) members: &'a ::topology::Membership<Member>,
}

impl From<racer_wire::control::Member> for Member {
    fn from(value: racer_wire::control::Member) -> Self {
        Self {
            node: value.node,
            shares: value.shares,
            peer_endpoint: value.peer_endpoint,
            rails: value.rails,
            site: value.site,
        }
    }
}
impl From<Member> for racer_wire::control::Member {
    fn from(value: Member) -> Self {
        Self {
            node: value.node,
            shares: value.shares,
            peer_endpoint: value.peer_endpoint,
            rails: value.rails,
            site: value.site,
        }
    }
}

impl Membership {
    pub fn validate(version: MembershipVersion, members: Vec<Member>) -> Result<Self> {
        Self::validate_with_predecessor(version, members, None)
    }
    /// Validate application metadata and reuse ID-stable predecessor adjacency.
    pub(crate) fn validate_with_predecessor(
        version: MembershipVersion,
        members: Vec<Member>,
        old: Option<&Self>,
    ) -> Result<Self> {
        Self::build(version, members, None, old)
    }

    /// Validate a publication's members and pools. Every cache of a pool
    /// places its pages over that pool's members only. A publication
    /// without pools has no mesh.
    pub(crate) fn validate_with_pools(
        version: MembershipVersion,
        members: Vec<Member>,
        pools: Vec<racer_wire::control::Pool>,
        old: Option<&Self>,
    ) -> Result<Self> {
        Self::build(version, members, Some(pools), old)
    }

    /// `pools: None` builds one default pool and maps no caches, so every
    /// cache uses every member.
    fn build(
        version: MembershipVersion,
        mut members: Vec<Member>,
        pools: Option<Vec<racer_wire::control::Pool>>,
        old: Option<&Self>,
    ) -> Result<Self> {
        if version.0 == 0 || members.len() > MAX_MEMBERS {
            return Err(Error::InvalidConfiguration);
        }
        for member in &mut members {
            if !valid_identity(&member.node.0) {
                return Err(Error::InvalidConfiguration);
            }
            racer_wire::control::validate_member_metadata(&member.peer_endpoint, &member.site)
                .and_then(|()| racer_wire::control::normalize_rails(&mut member.rails))
                .map_err(|_| Error::InvalidConfiguration)?;
        }
        // Compute once per publication, never from a request's selected route.
        // A partially equipped hop must fall back rather than rehash the page.
        let rail_domain: Vec<_> = members
            .iter()
            .flat_map(|m| m.rails.iter().map(|r| r.rail))
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        let retained_bytes = std::mem::size_of::<Self>()
            + rail_domain.capacity() * std::mem::size_of::<racer_wire::control::RailId>()
            + members
                .iter()
                .map(|m| {
                    m.node.0.capacity()
                        + m.peer_endpoint.capacity()
                        + m.site.capacity()
                        + m.rails.capacity() * std::mem::size_of::<RailMapping>()
                        + m.rails.iter().map(|r| r.device.capacity()).sum::<usize>()
                })
                .sum::<usize>();
        let wire_pools = pools.unwrap_or_else(|| {
            vec![racer_wire::control::Pool {
                id: racer_wire::control::PoolId::default_pool(),
                rank: 0,
                members: None,
                caches: Vec::new(),
            }]
        });
        // Wire pool members index the members sorted by node ID.
        let mut sorted: Vec<&Member> = members.iter().collect();
        sorted.sort_unstable_by(|a, b| a.node.0.cmp(&b.node.0));
        let mut specs = Vec::with_capacity(wire_pools.len());
        let mut views = Vec::with_capacity(wire_pools.len());
        let mut cache_pools = std::collections::HashMap::new();
        for (index, pool) in wire_pools.into_iter().enumerate() {
            let id: Box<[u8]> = pool.id.0.as_bytes().into();
            let selected = match &pool.members {
                None => None,
                Some(indexes) => Some(
                    indexes
                        .iter()
                        .map(|&i| {
                            sorted
                                .get(i as usize)
                                .map(|m| (*m).clone())
                                .ok_or(Error::InvalidConfiguration)
                        })
                        .collect::<Result<Vec<_>>>()?,
                ),
            };
            let size = selected.as_ref().map_or(members.len(), Vec::len);
            if size > ::topology::FULL_MESH_MAX {
                // Every pool is a full mesh. The authority leaves larger pools
                // out, so a publication with one is rejected, never truncated.
                eprintln!(
                    "racer: stage=membership error=pool-too-large pool={} members={size} limit={}",
                    pool.id.0,
                    ::topology::FULL_MESH_MAX
                );
                return Err(Error::InvalidConfiguration);
            }
            for cache in pool.caches {
                if cache_pools.insert(cache, index).is_some() {
                    return Err(Error::InvalidConfiguration);
                }
            }
            specs.push(::topology::PoolSpec {
                id: id.clone(),
                rank: pool.rank,
                members: selected.as_ref().map(|selected| {
                    selected
                        .iter()
                        .map(|m| Box::<[u8]>::from(m.node.0.as_bytes()))
                        .collect()
                }),
            });
            let placement = match selected {
                None => None,
                Some(selected) => {
                    // Chain to the same pool's previous placement members so
                    // lineage keeps arrival generations.
                    let previous = old.map(|old| {
                        old.pools
                            .iter()
                            .find(|view| view.id == id)
                            .and_then(|view| view.placement.as_ref())
                            .unwrap_or(&old.inner)
                    });
                    Some(
                        match previous {
                            Some(previous) => ::topology::Membership::with_pools_and_predecessor(
                                selected,
                                Vec::new(),
                                previous,
                            ),
                            None => ::topology::Membership::with_pools(selected, Vec::new()),
                        }
                        .map_err(|_| Error::InvalidConfiguration)?,
                    )
                }
            };
            views.push(PoolView { id, placement });
        }
        let retained_bytes = retained_bytes
            + views
                .iter()
                .map(|view| {
                    std::mem::size_of::<PoolView>()
                        + view.id.len()
                        + view.placement.as_ref().map_or(0, |placement| {
                            placement.retained_bytes()
                                + placement
                                    .members()
                                    .iter()
                                    .map(|m| m.node.0.capacity() + m.peer_endpoint.capacity())
                                    .sum::<usize>()
                        })
                })
                .sum::<usize>()
            + cache_pools
                .keys()
                .map(|c| c.0.capacity() + 16)
                .sum::<usize>();
        Ok(Self {
            version,
            inner: match old {
                Some(old) => {
                    ::topology::Membership::with_pools_and_predecessor(members, specs, &old.inner)
                }
                None => ::topology::Membership::with_pools(members, specs),
            }
            .map_err(|_| Error::InvalidConfiguration)?,
            retained_bytes,
            rail_domain,
            rdma_edges: Default::default(),
            pools: views,
            cache_pools,
        })
    }

    /// The pool `cache` uses. A cache no pool lists (fixtures without
    /// published pools) uses every member.
    pub(crate) fn cache_pool(&self, cache: &racer_wire::control::CacheId) -> CachePool<'_> {
        match self.cache_pools.get(cache).map(|&i| &self.pools[i]) {
            Some(view) => CachePool {
                members: view.placement.as_ref().unwrap_or(&self.inner),
            },
            None => CachePool {
                members: &self.inner,
            },
        }
    }

    /// Whether `node` is a member of `cache`'s pool: it stores, serves, and
    /// reads that cache.
    pub fn serves(&self, cache: &racer_wire::control::CacheId, node: &NodeId) -> bool {
        self.cache_pool(cache)
            .members
            .position(node.0.as_bytes())
            .is_some()
    }

    /// Members of `cache`'s pool.
    pub fn pool_size(&self, cache: &racer_wire::control::CacheId) -> usize {
        self.cache_pool(cache).members.members().len()
    }

    /// Prepare bounded incremental ranking hints outside the publication lock.
    /// Larger changes use exact cooperative cold computation on demand.
    pub fn with_predecessor(mut self, old: &Membership) -> Self {
        self.inner = self.inner.with_predecessor(&old.inner);
        self
    }
    /// Local cache identity only. Routing still uses the authenticated version.
    #[cfg(test)]
    pub fn placement_identity(&self) -> [u8; 32] {
        self.inner.identity()
    }
    pub fn retained_bytes(&self) -> usize {
        self.retained_bytes + self.inner.retained_bytes()
    }
    pub fn members(&self) -> &[Member] {
        self.inner.members()
    }
    pub fn rail_domain(&self) -> &[racer_wire::control::RailId] {
        &self.rail_domain
    }
    pub fn position(&self, node: &NodeId) -> Result<usize> {
        self.inner
            .position(node.0.as_bytes())
            .ok_or(Error::IncompatibleMembership)
    }
    /// The local generation in which `node` arrived in this node's
    /// membership chain (`topology::Membership::since`); `None` for a
    /// non-member. Placement uses it for lineage handoff targets.
    pub fn since(&self, node: &NodeId) -> Option<u32> {
        self.inner.since(self.inner.position(node.0.as_bytes())?)
    }
    pub fn member(&self, node: &NodeId) -> Result<&Member> {
        Ok(&self.members()[self.position(node)?])
    }
    /// Whether `a` and `b` share a direct overlay edge, without allocating.
    /// Unknown members and `a == b` are not neighbors.
    pub fn is_neighbor(&self, a: &NodeId, b: &NodeId) -> bool {
        match (
            self.inner.position(a.0.as_bytes()),
            self.inner.position(b.0.as_bytes()),
        ) {
            (Some(a), Some(b)) => self.inner.is_neighbor(a, b),
            _ => false,
        }
    }
    pub fn neighbors(&self, node: &NodeId) -> Result<Vec<NodeId>> {
        let position = self.position(node)?;
        Ok(self
            .inner
            .neighbors(position)
            .into_iter()
            .map(|index| self.members()[index].node.clone())
            .collect())
    }
}

fn valid_identity(value: &str) -> bool {
    !value.is_empty() && value.len() <= 256 && value.bytes().all(|byte| byte.is_ascii_graphic())
}

// Canonical slot encoding, placement, authenticated routing, and cancellation.
// Graph/search/weighted selection live in the runtime-independent topology crate.

/// Per-worker placement: ranks every lookup on demand over the cache's pool.
pub struct Placement;

#[derive(Clone, Debug)]
pub struct Candidates {
    pub membership: std::sync::Arc<crate::topology::Membership>,
    pub ordered: Vec<NodeId>,
}

fn encoded_key(object: &ObjectId, page: PageNumber) -> Vec<u8> {
    let mut key = Vec::with_capacity(4 + object.cache.0.len() + 32 + 8);
    let length = u32::try_from(object.cache.0.len()).expect("validated cache ID fits u32");
    key.extend_from_slice(&length.to_be_bytes());
    key.extend_from_slice(object.cache.0.as_bytes());
    key.extend_from_slice(&object.key.0);
    key.extend_from_slice(&page.0.to_be_bytes());
    key
}

/// Fixed slot independent of object version and membership. Metadata passes page 0.
pub fn slot(object: &ObjectId, page: PageNumber) -> u32 {
    ::topology::slot::<Member>(&encoded_key(object, page))
}

/// Node IDs of positions in a pool's placement membership.
fn nodes(pool: &::topology::Membership<Member>, ranked: Vec<usize>) -> Vec<NodeId> {
    ranked
        .into_iter()
        .map(|i| pool.members()[i].node.clone())
        .collect()
}

fn placement_error(error: ::topology::Error) -> Error {
    match error {
        ::topology::Error::Overloaded => Error::Overloaded,
        ::topology::Error::SamplingExhausted => Error::Internal,
        _ => Error::InvalidConfiguration,
    }
}

impl Placement {
    pub fn new(_capacity: usize) -> Self {
        Self
    }

    fn scorer() -> ::topology::Placement {
        ::topology::Placement::new(0)
    }

    pub fn rank(
        &self,
        membership: std::sync::Arc<crate::topology::Membership>,
        object: &ObjectId,
        page: PageNumber,
    ) -> Candidates {
        let pool = membership.cache_pool(&object.cache);
        let ordered = nodes(
            pool.members,
            Self::scorer().rank(pool.members, &encoded_key(object, page)),
        );
        Candidates {
            membership,
            ordered,
        }
    }

    pub fn is_owner(
        &self,
        membership: &Membership,
        object: &ObjectId,
        page: PageNumber,
        node: &NodeId,
    ) -> bool {
        let pool = membership.cache_pool(&object.cache);
        Self::scorer().is_owner(pool.members, &encoded_key(object, page), |index| {
            &pool.members.members()[index].node == node
        })
    }

    /// Deterministic rank-0 coordinator node in `cache`'s pool for `prefill`.
    pub fn prefill_coordinator(
        membership: &Membership,
        cache: &racer_wire::control::CacheId,
        prefill: &racer_wire::control::PrefillId,
    ) -> Option<NodeId> {
        let pool = membership.cache_pool(cache);
        let mut key = Vec::with_capacity(cache.0.len() + 1 + prefill.0.len());
        key.extend_from_slice(cache.0.as_bytes());
        key.push(0);
        key.extend_from_slice(prefill.0.as_bytes());
        Self::scorer()
            .rank(pool.members, &key)
            .first()
            .copied()
            .map(|index| pool.members.members()[index].node.clone())
    }

    /// Deterministic rank-0 owner node in `object.cache`'s pool for `(object, page)`.
    pub fn primary_owner(
        membership: &Membership,
        object: &ObjectId,
        page: PageNumber,
    ) -> Option<NodeId> {
        let pool = membership.cache_pool(&object.cache);
        Self::scorer()
            .rank(pool.members, &encoded_key(object, page))
            .first()
            .copied()
            .map(|index| pool.members.members()[index].node.clone())
    }

    /// Rank synchronously with the same on-demand scorer.
    #[cfg(test)]
    pub fn rank_async<'a>(
        &'a self,
        membership: std::sync::Arc<crate::topology::Membership>,
        object: &ObjectId,
        page: PageNumber,
    ) -> Operation<'a, Candidates> {
        self.rank_scoped(membership, object, page, None)
    }

    pub fn rank_scoped<'a>(
        &'a self,
        membership: std::sync::Arc<crate::topology::Membership>,
        object: &ObjectId,
        page: PageNumber,
        scope: Option<&'a crate::runtime::RequestScope>,
    ) -> Operation<'a, Candidates> {
        let key = encoded_key(object, page);
        let cache = object.cache.clone();
        Box::pin(async move {
            if let Some(scope) = scope {
                scope.check()?;
            }
            let pool = membership.cache_pool(&cache);
            let ranked = Self::scorer()
                .rank_async(pool.members, &key)
                .await
                .map_err(placement_error)?;
            if let Some(scope) = scope {
                scope.check()?;
            }
            Ok(Candidates {
                ordered: nodes(pool.members, ranked),
                membership: membership.clone(),
            })
        })
    }
}

#[derive(Clone, Debug)]
pub struct Route {
    pub membership: std::sync::Arc<crate::topology::Membership>,
    pub nodes: Vec<NodeId>,
}
/// Signed state of one direct exchange. Retries preserve the deadline.
#[derive(Clone, Debug)]
pub struct RouteBudget {
    pub membership: racer_wire::control::MembershipVersion,
    pub request: RequestId,
    pub attempt: AttemptId,
    pub destination: NodeId,
    /// Acquisition credits transferred from the caller, never replenished by a hop.
    pub remaining_attempts: u32,
    pub deadline: Deadline,
}
impl From<racer_core::route::RouteFault> for Error {
    fn from(fault: racer_core::route::RouteFault) -> Self {
        use racer_core::route::RouteFault;
        match fault {
            RouteFault::DeadlineExceeded => Self::DeadlineExceeded,
            RouteFault::Invalid => Self::InvalidRequest,
        }
    }
}
impl Error {
    /// The failure class the sans-IO peer decisions (`racer_core::route`) read.
    pub fn fault(&self) -> racer_core::route::Fault {
        use racer_core::route::Fault;
        match self {
            Self::Overloaded => Fault::Overloaded,
            Self::Unavailable => Fault::Unavailable,
            Self::Io => Fault::Io,
            Self::Os(_) => Fault::Os,
            Self::DeadlineExceeded => Fault::DeadlineExceeded,
            Self::BadGateway => Fault::BadGateway,
            Self::CorruptRecord => Fault::CorruptRecord,
            Self::Canceled => Fault::Canceled,
            Self::HopBudgetExhausted => Fault::HopBudgetExhausted,
            Self::IncompatibleMembership => Fault::IncompatibleMembership,
            Self::NotFound => Fault::NotFound,
            Self::VersionUnavailable => Fault::VersionUnavailable,
            Self::Unauthorized => Fault::Unauthorized,
            Self::OriginForbidden => Fault::OriginForbidden,
            Self::MissingKey => Fault::MissingKey,
            _ => Fault::Other,
        }
    }
}
impl RouteBudget {
    fn validate_at(&self, now: Instant) -> Result<()> {
        racer_core::route::validate(self.deadline.0, now).map_err(Into::into)
    }
}

/// Direct routes from this worker, filtered by peer health.
pub struct Paths {
    health: Rc<LinkHealth>,
    /// Membership version whose neighbors last bounded the link records.
    retained: std::cell::Cell<u64>,
}
impl Paths {
    pub fn link_health(&self) -> Rc<LinkHealth> {
        self.health.clone()
    }
    pub fn new(health: Rc<LinkHealth>) -> Self {
        Self {
            health,
            retained: std::cell::Cell::new(0),
        }
    }

    /// The route from `from` to the budget's destination: the direct link
    /// when both share a pool, or `[from]` to itself. A blocked link fails
    /// with [`Error::Unavailable`]; nothing relays around it.
    pub fn shortest(
        &self,
        membership: std::sync::Arc<crate::topology::Membership>,
        from: &NodeId,
        budget: &RouteBudget,
    ) -> Result<Route> {
        self.shortest_probe(membership, from, budget, false)
    }

    /// Like [`Self::shortest`]. With `ping`, the destination is not routed
    /// around for silence: an origin's recovery ping must be able to reach
    /// the peer it holds silent. Its circuit still applies.
    pub fn shortest_probe(
        &self,
        membership: std::sync::Arc<crate::topology::Membership>,
        from: &NodeId,
        budget: &RouteBudget,
        ping: bool,
    ) -> Result<Route> {
        let now = self.health.now();
        budget.validate_at(now)?;
        if membership.version != budget.membership {
            return Err(Error::IncompatibleMembership);
        }
        let source = membership.position(from)?;
        let to = membership.position(&budget.destination)?;
        self.retain(&membership, source);
        let destination = &budget.destination;
        let mut blocked = false;
        let nodes = membership
            .inner
            .route(source, to, |_| {
                blocked = !self.available(destination, ping, now);
                blocked
            })
            .map_err(map_error)?
            .into_iter()
            .map(|index| membership.members()[index].node.clone())
            .collect();
        Ok(Route { membership, nodes })
    }

    /// Whether the link to `node` may carry a new exchange.
    fn available(&self, node: &NodeId, ping: bool, now: Instant) -> bool {
        if ping {
            self.health.circuit_available(node, now)
        } else {
            self.health.available_at(node, now).unwrap_or(false)
        }
    }

    /// Drop link records of former neighbors, once per membership version.
    fn retain(&self, membership: &Membership, source: usize) {
        if self.retained.get() == membership.version.0 {
            return;
        }
        self.retained.set(membership.version.0);
        let neighbors: Vec<_> = membership
            .inner
            .neighbors(source)
            .into_iter()
            .map(|i| membership.members()[i].node.clone())
            .collect();
        self.health.retain_neighbors(&neighbors);
    }
}
fn map_error(error: ::topology::Error) -> Error {
    match error {
        ::topology::Error::InvalidQuery => Error::InvalidRequest,
        ::topology::Error::Unreachable => Error::Unavailable,
        _ => Error::Internal,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A destination whose ping went unanswered is
    /// silent: unavailable for routing until it answers anything.
    #[test]
    fn a_silent_peer_is_routed_around_until_it_answers() {
        let clock = racer_io::SimClock::new(1);
        let sim_ctx = clock.ctx(0);
        // Health, `sent`, and `now` all read the simulated clock, so advancing
        // it is what makes the exchange overdue.
        let health = LinkHealth::on(sim_ctx.clock.clone())
            .with_silence(Duration::from_secs(10), Duration::from_secs(2));
        let peer = NodeId("peer".into());
        let page = crate::model::PageId {
            version: crate::model::ObjectVersion {
                object: ObjectId {
                    cache: CacheId("cache".into()),
                    key: crate::model::CacheKey([7; 32]),
                },
                etag: crate::model::StrongEtag::test_value("v"),
            },
            number: PageNumber(3),
        };
        let sent = sim_ctx.clock.now();
        clock.advance(Duration::from_secs(2));
        // One unanswered exchange over the last link asks nothing yet.
        assert!(!health.silence_timed_out(
            &peer,
            page.clone(),
            sent,
            racer_core::liveness::LINK_TIMEOUTS
        ));
        assert!(health.silence_timed_out(
            &peer,
            page.clone(),
            sent,
            racer_core::liveness::LINK_TIMEOUTS
        ));
        let now = sim_ctx.clock.now();
        assert_eq!(health.due_pings(now, 8), vec![(peer.clone(), page.clone())]);
        assert!(health.available(&peer).unwrap());
        // A relay's overload proves nothing; an unanswered ping does.
        assert!(!health.ping_outcome(&peer, None, now));
        assert!(!health.silent(&peer));
        assert!(health.ping_outcome(&peer, Some(false), now));
        assert!(health.silent(&peer));
        assert!(!health.available(&peer).unwrap());
        // Pinged again after the hold; an answer clears it.
        assert!(health.due_pings(now, 8).is_empty());
        clock.advance(Duration::from_secs(20));
        let later = sim_ctx.clock.now();
        assert_eq!(health.due_pings(later, 8).len(), 1);
        assert!(!health.ping_outcome(&peer, Some(true), later));
        assert!(!health.silent(&peer));
        assert!(health.available(&peer).unwrap());
    }

    pub(crate) mod fixtures {
        use super::*;
        use crate::model::*;
        use crate::topology::Member;
        use crate::topology::Membership;
        use std::num::NonZeroU32;
        use std::sync::Arc;

        pub(crate) fn member(index: usize, shares: u32) -> Member {
            Member {
                node: NodeId(format!("node-{index:06}")),
                shares: NonZeroU32::new(shares).unwrap(),
                peer_endpoint: "127.0.0.1:8080".into(),
                rails: vec![],
                site: String::new(),
            }
        }
        /// `count` members in one default pool. Above the full mesh limit
        /// the publication has no pools: placement only, no links.
        pub(crate) fn membership(count: usize) -> std::sync::Arc<crate::topology::Membership> {
            let members = (0..count).map(|i| member(i, 4)).collect();
            Arc::new(
                if count > ::topology::FULL_MESH_MAX {
                    Membership::validate_with_pools(MembershipVersion(1), members, vec![], None)
                } else {
                    Membership::validate(MembershipVersion(1), members)
                }
                .unwrap(),
            )
        }
        pub(crate) fn object() -> ObjectId {
            ObjectId {
                cache: CacheId("cache-a".into()),
                key: CacheKey([0x42; 32]),
            }
        }
    }

    pub(crate) mod circuits_tests {
        use super::*;
        use crate::model::PageNumber;
        use crate::topology::Placement;
        use crate::topology::tests::fixtures::membership;
        use crate::topology::tests::fixtures::object;
        #[test]
        fn owned_half_open_probe_remains_exclusive_until_completion_or_drop() {
            let health = LinkHealth::new(1, racer_io::Clock::host());
            let node = NodeId("peer".into());
            let now = racer_io::Clock::host().now();
            health
                .observe_at(
                    &node,
                    PeerOutcome::PeerFailure,
                    now - Duration::from_secs(60),
                )
                .unwrap();
            let probe = health.acquire(&node).unwrap();
            let later = now + Duration::from_secs(60);
            assert_eq!(
                health.acquire_at(&node, later).err(),
                Some(Error::Unavailable)
            );
            drop(probe);
            assert!(health.acquire_at(&node, later).is_ok());
            // A probe that sent nothing leaves the peer eligible at once.
            let probe = health.acquire_at(&node, later).unwrap();
            probe.cancel();
            assert!(health.available_at(&node, later).unwrap());
        }
        #[test]
        fn endpoint_application_errors_do_not_open_circuits_and_probes_are_bounded() {
            let health = LinkHealth::new(2, racer_io::Clock::host());
            let endpoint = NodeId("origin".into());
            for error in [
                Error::Unauthorized,
                Error::NotFound,
                Error::VersionUnavailable,
            ] {
                assert_eq!(
                    futures::executor::block_on(
                        health.run(&endpoint, async { Err::<(), _>(error) })
                    ),
                    Err(error)
                );
                assert_eq!(health.tracked_links(), 0);
            }
            assert_eq!(
                futures::executor::block_on(
                    health.run(&endpoint, async { Err::<(), _>(Error::Io) })
                ),
                Err(Error::Io)
            );
            assert_eq!(
                futures::executor::block_on(health.run(&endpoint, async {
                    panic!("open circuit attempted I/O");
                    #[allow(unreachable_code)]
                    Ok(())
                })),
                Err(Error::Unavailable)
            );
        }
        #[test]
        fn circuit_backoff_probes_success_and_isolation() {
            let first = LinkHealth::new(2, racer_io::Clock::host());
            let second = LinkHealth::new(2, racer_io::Clock::host());
            let node = NodeId("a".into());
            let now = Instant::now();
            let work = first.acquire_at(&node, now).unwrap();
            work.observe(PeerOutcome::PeerFailure);
            drop(work);
            assert_eq!(first.failures(&node), 1);
            assert!(!first.available_at(&node, now).unwrap());
            assert!(second.available_at(&node, now).unwrap());
            // The backoff is renewed from the drop, on the host clock.
            let retry = racer_io::Clock::host().now() + first.backoff(&node, 1);
            assert!(first.available_at(&node, retry).unwrap());
            let probe = first.acquire_at(&node, retry).unwrap();
            assert!(first.acquire_at(&node, retry).is_err());
            probe.observe(PeerOutcome::PeerFailure);
            assert_eq!(first.failures(&node), 2);
            assert!(first.backoff(&node, 3) > first.backoff(&node, 1));
            probe.observe(PeerOutcome::Verified);
            assert_eq!(first.failures(&node), 2, "stale evidence is ignored");
            drop(probe);
            first
                .observe_at(&node, PeerOutcome::Verified, retry)
                .unwrap();
            assert!(first.available_at(&node, retry).unwrap());
            for failures in [1, 2, 10, u32::MAX] {
                assert!(first.backoff(&node, failures) <= Duration::from_secs(10));
            }
            assert_ne!(
                first.backoff(&node, 3),
                first.backoff(&NodeId("b".into()), 3)
            );
        }
        #[test]
        fn capacity_and_placement_are_independent() {
            let health = LinkHealth::new(1, racer_io::Clock::host());
            let members = membership(3);
            let placement = Placement::new(1);
            let before = placement
                .rank(members.clone(), &object(), PageNumber(0))
                .ordered;
            health
                .observe(&before[0], PeerOutcome::PeerFailure)
                .unwrap();
            // A full table evicts its oldest idle peer.
            health
                .observe(&before[1], PeerOutcome::PeerFailure)
                .unwrap();
            assert_eq!(health.tracked_links(), 1);
            assert!(health.available(&before[0]).unwrap());
            assert!(!health.available(&before[1]).unwrap());
            // A table full of peers with admitted work refuses new ones.
            let _busy = LinkHealth::new(1, racer_io::Clock::host());
            let permit = _busy.acquire(&before[0]).unwrap();
            assert_eq!(
                _busy.observe(&before[1], PeerOutcome::PeerFailure),
                Err(Error::Overloaded)
            );
            drop(permit);
            assert_eq!(
                before,
                placement.rank(members, &object(), PageNumber(0)).ordered
            );
            health.retain_neighbors(&[]);
            assert_eq!(health.tracked_links(), 0);
        }
        #[test]
        fn default_capacity_evicts_the_oldest_peer() {
            let env = racer_io::Env::host();
            let health = LinkHealth::on(env.ctx.clock.clone());
            let independent = LinkHealth::on(env.ctx.clock.clone());
            let now = Instant::now();
            for i in 0..LINK_HEALTH_CAPACITY {
                health
                    .observe_at(&NodeId(format!("peer-{i}")), PeerOutcome::PeerFailure, now)
                    .unwrap();
            }
            assert_eq!(health.tracked_links(), LINK_HEALTH_CAPACITY);
            assert_eq!(independent.tracked_links(), 0);
            assert!(
                independent
                    .available_at(&NodeId("peer-0".into()), now)
                    .unwrap()
            );
            for i in 0..LINK_HEALTH_CAPACITY {
                assert!(
                    !health
                        .available_at(&NodeId(format!("peer-{i}")), now)
                        .unwrap()
                );
            }
            health
                .observe_at(&NodeId("overflow".into()), PeerOutcome::PeerFailure, now)
                .unwrap();
            assert_eq!(health.tracked_links(), LINK_HEALTH_CAPACITY);
            assert!(health.available_at(&NodeId("peer-0".into()), now).unwrap());
            assert!(!health.available_at(&NodeId("peer-1".into()), now).unwrap());
        }
    }

    pub(crate) mod hash_tests {
        use super::*;
        use crate::topology::tests::fixtures;
        #[test]
        fn full_domain_separated_digest_vectors() {
            for (name, kind, expected) in [
                (
                    b"racer/slot/v1\0".as_slice(),
                    0,
                    "d8b632a58acf4dc92ccc3abe711290968975c95221982118f58393fbdead4781",
                ),
                (
                    b"racer/hrw/v1\0",
                    1,
                    "e41095812e885f6f0ae7e3c1a93d8ec04999df01dbb5820765c7e972b2c07a9c",
                ),
                (
                    b"racer/rail/v1\0",
                    0,
                    "5f57aa16d39d63c738294a99c9f7311ad8169aeee1c75adeafe75c09e6eee2e5",
                ),
            ] {
                let mut hash = hash_domain(name);
                if kind == 1 {
                    hash.update(887651u32.to_be_bytes());
                    hash_bytes(&mut hash, b"node-000000");
                } else {
                    hash_object(&mut hash, &fixtures::object(), PageNumber(0));
                }
                let actual: String = hash_finish(hash)
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect();
                assert_eq!(actual, expected);
            }
        }
    }

    pub(crate) mod pool_tests {
        use super::*;
        use crate::model::{CacheKey, PageNumber};
        use crate::topology::tests::fixtures::member;
        use racer_wire::control::{Pool, PoolId};

        pub(crate) const NARROW: &str = "44444444-4444-4444-8444-444444444444";
        const SELECTED: &str = "sel-0123456789abcdef0123456789abcdef";

        fn cache(name: &str) -> CacheId {
            CacheId(name.into())
        }

        /// `count` members; cache `wide` uses the default pool and cache
        /// `narrow` the selector pool of `selected` member indexes.
        pub(crate) fn pooled(
            version: u64,
            count: usize,
            selected: Vec<u32>,
            old: Option<&Membership>,
        ) -> Membership {
            Membership::validate_with_pools(
                MembershipVersion(version),
                (0..count).map(|i| member(i, 4)).collect(),
                vec![
                    Pool {
                        id: PoolId::default_pool(),
                        rank: 0,
                        members: None,
                        caches: vec![cache("wide")],
                    },
                    Pool {
                        id: PoolId(SELECTED.into()),
                        rank: 1 << 32,
                        members: Some(selected),
                        caches: vec![cache(NARROW)],
                    },
                ],
                old,
            )
            .unwrap()
        }

        fn object(name: &str, key: u8) -> ObjectId {
            ObjectId {
                cache: cache(name),
                key: CacheKey([key; 32]),
            }
        }

        #[test]
        fn selector_pool_pages_are_owned_only_by_pool_members() {
            let selected: Vec<u32> = vec![1, 4, 7, 9, 12, 15, 18];
            let membership = Arc::new(pooled(1, 20, selected.clone(), None));
            let inside: Vec<NodeId> = selected
                .iter()
                .map(|&i| member(i as usize, 4).node)
                .collect();
            let placement = Placement::new(64);
            let mut outside_default = false;
            for key in 0..64 {
                let narrow =
                    placement.rank(membership.clone(), &object(NARROW, key), PageNumber(0));
                assert_eq!(narrow.ordered.len(), 3);
                assert!(narrow.ordered.iter().all(|node| inside.contains(node)));
                for node in &narrow.ordered {
                    assert!(placement.is_owner(
                        &membership,
                        &object(NARROW, key),
                        PageNumber(0),
                        node
                    ));
                }
                let wide = placement.rank(membership.clone(), &object("wide", key), PageNumber(0));
                outside_default |= wide.ordered.iter().any(|node| !inside.contains(node));
            }
            assert!(outside_default, "the default pool ranks every member");
            assert!(membership.serves(&cache(NARROW), &inside[0]));
            assert!(!membership.serves(&cache(NARROW), &member(0, 4).node));
            assert!(membership.serves(&cache("wide"), &member(0, 4).node));
            assert_eq!(membership.pool_size(&cache(NARROW)), selected.len());
            assert_eq!(membership.pool_size(&cache("wide")), 20);
            // Async ranking agrees with the synchronous one.
            let ranked = futures::executor::block_on(placement.rank_async(
                membership.clone(),
                &object(NARROW, 3),
                PageNumber(0),
            ))
            .unwrap();
            assert!(ranked.ordered.iter().all(|node| inside.contains(node)));
        }

        #[test]
        fn an_empty_pool_has_no_owners() {
            let membership = Arc::new(pooled(1, 8, vec![], None));
            let placement = Placement::new(8);
            let ranked = placement.rank(membership.clone(), &object(NARROW, 1), PageNumber(0));
            assert!(ranked.ordered.is_empty());
            assert!(!membership.serves(&cache(NARROW), &member(0, 4).node));
        }

        #[test]
        fn pool_membership_changes_follow_the_publication() {
            let old = pooled(1, 20, vec![0, 1, 2], None);
            let next = pooled(2, 20, vec![1, 2, 3], Some(&old));
            let joined = member(3, 4).node;
            let left = member(0, 4).node;
            assert!(!old.serves(&cache(NARROW), &joined));
            assert!(next.serves(&cache(NARROW), &joined));
            assert!(old.serves(&cache(NARROW), &left));
            assert!(!next.serves(&cache(NARROW), &left));
            let placement = Placement::new(64);
            let next = Arc::new(next);
            for key in 0..16 {
                let ranked = placement.rank(next.clone(), &object(NARROW, key), PageNumber(0));
                assert!(!ranked.ordered.contains(&left));
            }
        }

        #[test]
        fn unlisted_caches_use_every_member() {
            let membership = Arc::new(pooled(1, 10, vec![2], None));
            let placement = Placement::new(8);
            let ranked = placement.rank(membership.clone(), &object("other", 1), PageNumber(0));
            assert_eq!(ranked.ordered.len(), 3);
            assert_eq!(membership.pool_size(&cache("other")), 10);
        }

        /// Every pool is a full mesh of at most 256 members. A publication
        /// with a larger pool, or more than 256 members and no pools, is
        /// rejected rather than truncated.
        #[test]
        fn pools_over_the_full_mesh_limit_are_rejected() {
            let limit = ::topology::FULL_MESH_MAX;
            let wide = |count: usize, selected: Vec<u32>| {
                Membership::validate_with_pools(
                    MembershipVersion(1),
                    (0..count).map(|i| member(i, 4)).collect(),
                    vec![Pool {
                        id: PoolId(SELECTED.into()),
                        rank: 0,
                        members: Some(selected),
                        caches: vec![cache(NARROW)],
                    }],
                    None,
                )
            };
            let fits = wide(limit + 20, (0..limit as u32).collect()).unwrap();
            assert_eq!(fits.pool_size(&cache(NARROW)), limit);
            assert_eq!(
                wide(limit + 20, (0..=limit as u32).collect()).unwrap_err(),
                Error::InvalidConfiguration
            );
            assert_eq!(
                Membership::validate(
                    MembershipVersion(1),
                    (0..=limit).map(|i| member(i, 4)).collect()
                )
                .unwrap_err(),
                Error::InvalidConfiguration
            );
            assert!(
                Membership::validate(
                    MembershipVersion(1),
                    (0..limit).map(|i| member(i, 4)).collect()
                )
                .is_ok()
            );
        }
    }

    pub(crate) mod membership_tests {
        use super::*;
        use crate::topology::tests::fixtures::member;
        use racer_wire::control::RailId;
        use racer_wire::control::RailMapping;

        #[test]
        fn wire_member_adapter_preserves_publication_fields_at_validation() {
            let publication = racer_wire::control::decode_publication(include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/wire/testdata/publication.json"
            )))
            .unwrap();
            let membership = Membership::validate(
                publication.membership_version,
                publication
                    .members
                    .iter()
                    .cloned()
                    .map(Member::from)
                    .collect(),
            )
            .unwrap();
            for wire in &publication.members {
                let local = membership.member(&wire.node).unwrap();
                assert_eq!(local.node, wire.node);
                assert_eq!(local.shares, wire.shares);
                assert_eq!(local.peer_endpoint, wire.peer_endpoint);
                assert_eq!(local.site, wire.site);
                let mut expected = wire.rails.clone();
                expected.sort_unstable_by(|a, b| {
                    (a.rail, &a.device, a.port).cmp(&(b.rail, &b.device, b.port))
                });
                assert_eq!(local.rails, expected);
            }
            let roundtrip = racer_wire::control::Publication {
                members: membership
                    .members()
                    .iter()
                    .cloned()
                    .map(Into::into)
                    .collect(),
                ..publication.clone()
            };
            assert_eq!(
                racer_wire::control::canonical_content(&roundtrip).unwrap(),
                racer_wire::control::canonical_content(&publication).unwrap()
            );
        }

        #[test]
        fn site_label_grammar_and_retained_bytes() {
            for site in ["", "A", "Site_1.west-2", &"a".repeat(63)] {
                let mut node = member(0, 1);
                node.site = site.into();
                assert!(Membership::validate(MembershipVersion(1), vec![node]).is_ok());
            }
            for site in ["-a", "a-", ".a", "a_", "a/b", "a b", "é", &"a".repeat(64)] {
                let mut node = member(0, 1);
                node.site = site.into();
                assert!(Membership::validate(MembershipVersion(1), vec![node]).is_err());
            }
            let original = Membership::validate(MembershipVersion(1), vec![member(0, 1)]).unwrap();
            let mut node = member(0, 1);
            node.site = "west".into();
            let changed = Membership::validate(MembershipVersion(2), vec![node]).unwrap();
            assert_eq!(changed.placement_identity(), original.placement_identity());
            assert_eq!(changed.retained_bytes(), original.retained_bytes() + 4);
        }

        #[test]
        fn validates_and_freezes_sorted_members() {
            let input = vec![member(2, 1), member(0, u32::MAX), member(1, 4)];
            let membership = Membership::validate(MembershipVersion(1), input).unwrap();
            assert_eq!(
                membership
                    .members()
                    .iter()
                    .map(|m| m.node.clone())
                    .collect::<Vec<_>>(),
                (0..3).map(|i| member(i, 1).node).collect::<Vec<_>>()
            );
            assert_eq!(
                membership.member(&member(0, 1).node).unwrap().shares.get(),
                u32::MAX
            );
            assert_eq!(
                membership.position(&NodeId("absent".into())),
                Err(Error::IncompatibleMembership)
            );
            assert!(Membership::validate(MembershipVersion(1), vec![]).is_ok());
        }

        #[test]
        fn retained_bytes_add_only_nested_application_allocations() {
            let mut node = member(0, 4);
            node.site = "west".into();
            node.rails.push(RailMapping {
                rail: RailId(1),
                device: "fabric".into(),
                port: 1,
                gid: None,
                numa_node: None,
            });
            let old = Membership::validate(MembershipVersion(1), vec![]).unwrap();
            let membership = Membership::validate(MembershipVersion(2), vec![node])
                .unwrap()
                .with_predecessor(&old);
            let node = &membership.members()[0];
            let nested = node.node.0.capacity()
                + node.site.capacity()
                + node.peer_endpoint.capacity()
                + node.rails.capacity() * std::mem::size_of::<RailMapping>()
                + node.rails[0].device.capacity();
            assert_eq!(
                membership.retained_bytes(),
                std::mem::size_of::<Membership>()
                    + membership.inner.retained_bytes()
                    + membership.rail_domain.capacity() * std::mem::size_of::<RailId>()
                    + nested
                    // The default pool view: no separate placement members.
                    + std::mem::size_of::<PoolView>()
                    + racer_wire::control::PoolId::DEFAULT.len()
            );
        }

        #[test]
        fn rejects_bad_members_and_duplicate_rails() {
            assert!(Membership::validate(MembershipVersion(0), vec![]).is_err());
            assert!(Membership::validate(MembershipVersion(1), vec![member(0, 1); 2]).is_err());
            for endpoint in [
                "host:80",
                "127.0.0.1:0",
                "[::]:0",
                "[fe80::1%3]:80",
                "[fe80::1%eth0]:80",
                "garbage",
            ] {
                let mut node = member(0, 1);
                node.peer_endpoint = endpoint.into();
                assert!(Membership::validate(MembershipVersion(1), vec![node]).is_err());
            }
            let mut node = member(0, 1);
            node.rails = vec![
                RailMapping {
                    rail: RailId(0),
                    device: "a".into(),
                    port: 1,
                    gid: None,
                    numa_node: None
                };
                2
            ];
            assert!(Membership::validate(MembershipVersion(1), vec![node]).is_err());
            let mut node = member(0, 1);
            node.node.0.clear();
            assert!(Membership::validate(MembershipVersion(1), vec![node]).is_err());
        }

        #[test]
        fn fabric_matches_go_wire_utf8_and_control_contract() {
            // Includes the Go shared publication vector, whitespace/other controls
            // allowed by validRail, and names beyond the former local 256-byte cap.
            for fabric in [
                "β<&>\u{2028}".to_owned(),
                "网络 fabric 🚆".to_owned(),
                " \t\u{0001}\u{007f}".to_owned(),
                "é".repeat(257),
            ] {
                let mut node = member(0, 4);
                node.rails = vec![RailMapping {
                    rail: RailId(u16::MAX),
                    device: fabric.clone(),
                    port: 1,
                    gid: None,
                    numa_node: Some(u32::MAX as usize),
                }];
                let accepted = Membership::validate(MembershipVersion(1), vec![node]).unwrap();
                assert_eq!(
                    accepted.members()[0].rails[0].device.as_bytes(),
                    fabric.as_bytes()
                );
                assert_eq!(
                    accepted.members()[0].rails[0].numa_node,
                    Some(u32::MAX as usize)
                );
            }
            for fabric in ["", "\0", "\r", "\n", "β\0fabric", "β\rfabric", "β\nfabric"] {
                let mut node = member(0, 4);
                node.rails = vec![RailMapping {
                    rail: RailId(0),
                    device: fabric.into(),
                    port: 1,
                    gid: None,
                    numa_node: None,
                }];
                assert_eq!(
                    Membership::validate(MembershipVersion(1), vec![node]).unwrap_err(),
                    Error::InvalidConfiguration
                );
            }
        }

        #[test]
        fn endpoint_validation_matches_go_wire_without_reachability_policy() {
            for endpoint in [
                "0.0.0.0:80",
                "[::]:80",
                "224.0.0.1:80",
                "[ff02::1]:80",
                "[2001:db8::1]:7443",
                "192.0.2.1:65535",
            ] {
                let mut node = member(0, 4);
                node.peer_endpoint = endpoint.into();
                let accepted = Membership::validate(MembershipVersion(1), vec![node]).unwrap();
                assert_eq!(accepted.members()[0].peer_endpoint, endpoint);
            }
        }

        #[test]
        fn fabric_ascii_controls_match_wire_exactly() {
            for byte in 0u8..=127 {
                let mut node = member(0, 4);
                node.rails = vec![RailMapping {
                    rail: RailId(0),
                    device: format!("β{}fabric", char::from(byte)),
                    port: 1,
                    gid: None,
                    numa_node: None,
                }];
                assert_eq!(
                    Membership::validate(MembershipVersion(1), vec![node]).is_ok(),
                    !matches!(byte, 0 | b'\r' | b'\n'),
                    "ASCII byte {byte}",
                );
            }
        }

        #[test]
        fn numa_id_cannot_exceed_wire_u32() {
            if let Some(oversized) = (u32::MAX as usize).checked_add(1) {
                let mut node = member(0, 4);
                node.rails = vec![RailMapping {
                    rail: RailId(0),
                    device: "fabric".into(),
                    port: 1,
                    gid: None,
                    numa_node: Some(oversized),
                }];
                assert_eq!(
                    Membership::validate(MembershipVersion(1), vec![node]).unwrap_err(),
                    Error::InvalidConfiguration
                );
            }
        }
    }

    pub(crate) mod routing_tests {
        use super::*;
        use crate::topology::Membership;
        use crate::topology::tests::fixtures::member;
        use crate::topology::tests::fixtures::membership;
        use crate::topology::tests::fixtures::object;
        use racer_wire::control::MembershipVersion;
        use std::sync::Arc;

        #[test]
        fn golden_slot_and_weighted_ranking_vectors() {
            let members = Arc::new(
                Membership::validate(
                    MembershipVersion(1),
                    [1, 3, 6, 4]
                        .into_iter()
                        .enumerate()
                        .map(|(i, weight)| member(i, weight))
                        .collect(),
                )
                .unwrap(),
            );
            let placement = Placement::new(3);
            for (page, expected_slot, expected_order) in [
                (0, 887_651, [1, 3, 2]),
                (1, 348_931, [3, 2, 1]),
                (u64::MAX, 665_200, [2, 1, 3]),
            ] {
                assert_eq!(slot(&object(), PageNumber(page)), expected_slot);
                let ranking = placement.rank(members.clone(), &object(), PageNumber(page));
                assert_eq!(ranking.ordered, expected_order.map(|i| member(i, 1).node));
            }
        }

        #[test]
        fn addition_removal_preserve_survivor_order_and_old_snapshot_rankings() {
            let old = membership(12);
            let mut added = old.members().to_vec();
            added.push(member(12, 4));
            let added = Arc::new(Membership::validate(MembershipVersion(2), added).unwrap());
            let removed = Arc::new(
                Membership::validate(MembershipVersion(3), old.members()[1..].to_vec()).unwrap(),
            );
            let placement = Placement::new(6);
            for page in 0..100 {
                let original = placement
                    .rank(old.clone(), &object(), PageNumber(page))
                    .ordered;
                let extended = placement
                    .rank(added.clone(), &object(), PageNumber(page))
                    .ordered;
                let survivors: Vec<_> = extended
                    .iter()
                    .filter(|node| **node != member(12, 1).node)
                    .cloned()
                    .collect();
                assert_eq!(&original[..survivors.len()], survivors);
                let reduced = placement
                    .rank(removed.clone(), &object(), PageNumber(page))
                    .ordered;
                let survivors: Vec<_> = original
                    .iter()
                    .filter(|node| **node != member(0, 1).node)
                    .cloned()
                    .collect();
                assert_eq!(&reduced[..survivors.len()], survivors);
                assert_eq!(
                    placement
                        .rank(old.clone(), &object(), PageNumber(page))
                        .ordered,
                    original
                );
            }
        }

        #[test]
        fn small_clusters_order_invariance_and_nonplacement_changes() {
            let placement = Placement::new(10);
            for count in 0..=4 {
                assert_eq!(
                    placement
                        .rank(membership(count), &object(), PageNumber(0))
                        .ordered
                        .len(),
                    count.min(3)
                );
            }
            let original = membership(30);
            let mut changed = original.members().to_vec();
            changed.reverse();
            for node in &mut changed {
                node.peer_endpoint = "[::1]:9090".into();
                node.rails.clear();
            }
            let changed = Arc::new(Membership::validate(MembershipVersion(2), changed).unwrap());
            for page in 0..100 {
                assert_eq!(
                    placement
                        .rank(original.clone(), &object(), PageNumber(page))
                        .ordered,
                    placement
                        .rank(changed.clone(), &object(), PageNumber(page))
                        .ordered
                );
            }
        }

        #[test]
        fn on_demand_ranking_matches_a_fresh_scorer_under_churn() {
            let placement = Placement::new(0);
            let oracle = Placement::new(0);
            let mut old = membership(80);
            for generation in 2..42 {
                let mut members = old.members().to_vec();
                members.remove(generation as usize % members.len());
                members.push(member(100 + generation as usize, 4));
                members[generation as usize % 10].shares =
                    std::num::NonZeroU32::new(generation % 7 + 1).unwrap();
                let next = Arc::new(
                    Membership::validate(MembershipVersion(generation as u64), members)
                        .unwrap()
                        .with_predecessor(&old),
                );
                for page in 0..40 {
                    assert_eq!(
                        placement
                            .rank(next.clone(), &object(), PageNumber(page))
                            .ordered,
                        oracle
                            .rank(next.clone(), &object(), PageNumber(page))
                            .ordered,
                        "generation {generation} page {page}"
                    );
                }
                old = next;
            }
        }

        /// Owners of a fixed set of pages over 256 members with mixed shares,
        /// pinned to the scores this implementation produces. Any change to
        /// placement hashing, scoring, or tie-breaking moves pages between
        /// owners and must fail here.
        #[test]
        fn placement_scores_are_pinned_for_a_full_pool() {
            use sha2::Digest;
            let members = Arc::new(
                Membership::validate(
                    MembershipVersion(1),
                    (0..256)
                        .map(|i| crate::topology::tests::fixtures::member(i, [1, 2, 4, 7][i % 4]))
                        .collect(),
                )
                .unwrap(),
            );
            let placement = Placement::new(0);
            let mut digest = sha2::Sha256::new();
            let mut first = Vec::new();
            for page in 0..512u64 {
                let ordered = placement
                    .rank(members.clone(), &object(), PageNumber(page))
                    .ordered;
                assert_eq!(ordered.len(), 3);
                for node in &ordered {
                    let position = members.position(node).unwrap() as u32;
                    digest.update(position.to_be_bytes());
                    if page < 4 {
                        first.push(position);
                    }
                }
            }
            let digest: [u8; 32] = digest.finalize().into();
            assert_eq!(first, PINNED_FIRST);
            assert_eq!(hex(&digest), PINNED_DIGEST);
        }
        const PINNED_FIRST: [u32; 12] = [59, 114, 248, 173, 87, 35, 223, 78, 57, 193, 155, 27];
        const PINNED_DIGEST: &str =
            "cacd7ca0b53a81fa9d92db85a6415ed8613452f841f6568ce01d693d00543846";
        fn hex(bytes: &[u8]) -> String {
            bytes.iter().map(|b| format!("{b:02x}")).collect()
        }

        #[test]
        fn scoped_rank_checks_cancellation() {
            use crate::model::RequestId;
            use crate::runtime::RequestScope;
            let placement = Placement::new(0);
            let members = membership(256);
            let scope = RequestScope::host(
                RequestId([1; 16]),
                racer_io::Clock::host().now() + std::time::Duration::from_secs(30),
            )
            .unwrap();
            scope.cancel().unwrap();
            let result = futures::executor::block_on(placement.rank_scoped(
                members,
                &object(),
                PageNumber(0),
                Some(&scope),
            ));
            assert!(matches!(result, Err(Error::Canceled)));
        }
    }

    pub(crate) mod scenarios {
        use super::*;
        use crate::topology::tests::fixtures::membership;
        use std::time::Duration;
        fn budget(members: &std::sync::Arc<crate::topology::Membership>, to: usize) -> RouteBudget {
            RouteBudget {
                membership: members.version,
                request: RequestId([1; 16]),
                attempt: AttemptId([2; 16]),
                destination: members.members()[to].node.clone(),
                remaining_attempts: 3,
                deadline: Deadline(Instant::now() + Duration::from_secs(60)),
            }
        }
        /// Hold `peer` silent: two unanswered last links, then a failed ping.
        fn silence(health: &LinkHealth, peer: &NodeId) {
            let page = crate::model::PageId {
                version: crate::model::ObjectVersion {
                    object: crate::topology::tests::fixtures::object(),
                    etag: crate::model::StrongEtag::test_value("v"),
                },
                number: PageNumber(0),
            };
            let sent = Instant::now() - Duration::from_secs(5);
            for _ in 0..2 {
                health.silence_timed_out(
                    peer,
                    page.clone(),
                    sent,
                    racer_core::liveness::LINK_TIMEOUTS,
                );
            }
            assert_eq!(health.due_pings(Instant::now(), 8).len(), 1);
            assert!(health.ping_outcome(peer, Some(false), Instant::now()));
            assert!(health.silent(peer));
        }
        fn probe(
            paths: &Paths,
            members: &std::sync::Arc<crate::topology::Membership>,
            source: &NodeId,
            request: &RouteBudget,
            ping: bool,
        ) -> Result<Route> {
            paths.shortest_probe(members.clone(), source, request, ping)
        }
        /// Every route is the direct link. A blocked link fails at once and is
        /// never relayed around.
        #[test]
        fn routes_are_direct_and_never_relayed() {
            let env = racer_io::Env::host();
            let members = membership(200);
            let source = &members.members()[0].node;
            let health = Rc::new(LinkHealth::on(env.ctx.clock.clone()));
            let paths = Paths::new(health.clone());
            for to in [1, 57, 199] {
                let route = paths
                    .shortest(members.clone(), source, &budget(&members, to))
                    .unwrap();
                assert_eq!(
                    route.nodes,
                    vec![source.clone(), members.members()[to].node.clone()]
                );
            }
            let target = members.members()[57].node.clone();
            health
                .observe_at(
                    &target,
                    PeerOutcome::PeerFailure,
                    Instant::now() + Duration::from_secs(60),
                )
                .unwrap();
            assert_eq!(
                paths
                    .shortest(members.clone(), source, &budget(&members, 57))
                    .unwrap_err(),
                Error::Unavailable
            );
            // Members that share no pool cannot reach each other.
            let pool = |id: &str, members: Vec<u32>| racer_wire::control::Pool {
                id: racer_wire::control::PoolId(id.into()),
                rank: 0,
                members: Some(members),
                caches: vec![],
            };
            let split = Arc::new(
                Membership::validate_with_pools(
                    racer_wire::control::MembershipVersion(1),
                    (0..4)
                        .map(|i| crate::topology::tests::fixtures::member(i, 1))
                        .collect(),
                    vec![pool("a", vec![0, 1]), pool("b", vec![2, 3])],
                    None,
                )
                .unwrap(),
            );
            let from = &split.members()[0].node;
            assert_eq!(
                paths
                    .shortest(split.clone(), from, &budget(&split, 3))
                    .unwrap_err(),
                Error::Unavailable
            );
            assert_eq!(
                paths
                    .shortest(split.clone(), from, &budget(&split, 1))
                    .unwrap()
                    .nodes
                    .len(),
                2
            );
        }
        /// An origin's recovery ping to a neighbor it holds silent goes over
        /// the direct link; other requests fail, and an open circuit still
        /// blocks the ping.
        #[test]
        fn a_ping_reaches_the_silent_neighbor_it_tests() {
            let env = racer_io::Env::host();
            let members = membership(200);
            let source = &members.members()[0].node;
            let target = members.members()[1].node.clone();
            let health = Rc::new(
                LinkHealth::on(env.ctx.clock.clone())
                    .with_silence(Duration::from_secs(1), Duration::from_secs(1)),
            );
            let paths = Paths::new(health.clone());
            let request = budget(&members, 1);
            for ping in [false, true] {
                let route = probe(&paths, &members, source, &request, ping).unwrap();
                assert_eq!(route.nodes[1], target);
            }
            silence(&health, &target);
            assert_eq!(
                probe(&paths, &members, source, &request, false).unwrap_err(),
                Error::Unavailable
            );
            let route = probe(&paths, &members, source, &request, true).unwrap();
            assert_eq!(route.nodes, vec![source.clone(), target.clone()]);
            health
                .observe_at(
                    &target,
                    PeerOutcome::PeerFailure,
                    Instant::now() + Duration::from_secs(60),
                )
                .unwrap();
            assert_eq!(
                probe(&paths, &members, source, &request, true).unwrap_err(),
                Error::Unavailable
            );
        }
        #[test]
        fn budget_deadline_and_membership_errors() {
            let env = racer_io::Env::host();
            let members = membership(200);
            let source = &members.members()[0].node;
            let paths = Paths::new(Rc::new(LinkHealth::on(env.ctx.clock.clone())));
            let request = budget(&members, 199);
            for (case, expected) in [
                (3, Error::DeadlineExceeded),
                (4, Error::IncompatibleMembership),
            ] {
                let mut blocked = request.clone();
                match case {
                    3 => blocked.deadline = Deadline(Instant::now()),
                    _ => blocked.membership = racer_wire::control::MembershipVersion(2),
                }
                assert_eq!(
                    paths
                        .shortest(members.clone(), source, &blocked)
                        .unwrap_err(),
                    expected
                );
            }
            assert_eq!(
                paths
                    .shortest(members.clone(), source, &budget(&members, 0))
                    .unwrap()
                    .nodes,
                vec![source.clone()]
            );
            assert_eq!(
                map_error(::topology::Error::SamplingExhausted),
                Error::Internal
            );
            assert_eq!(
                placement_error(::topology::Error::SamplingExhausted),
                Error::Internal
            );
        }
        #[test]
        fn rejects_unknown_and_empty_membership() {
            let empty = membership(0);
            assert!(empty.neighbors(&NodeId("unknown".into())).is_err());
            let one = membership(1);
            assert!(one.neighbors(&one.members()[0].node).unwrap().is_empty());
        }

        #[test]
        fn is_neighbor_matches_allocated_neighbors() {
            let members = membership(100);
            let unknown = NodeId("unknown".into());
            for source in members.members() {
                let neighbors = members.neighbors(&source.node).unwrap();
                for other in members.members() {
                    assert_eq!(
                        members.is_neighbor(&source.node, &other.node),
                        neighbors.contains(&other.node)
                    );
                }
                assert!(!members.is_neighbor(&source.node, &source.node));
                assert!(!members.is_neighbor(&source.node, &unknown));
                assert!(!members.is_neighbor(&unknown, &source.node));
            }
        }

        /// Link records of former neighbors are dropped once per membership
        /// version, not on every route.
        #[test]
        fn routes_retain_only_current_neighbors_once_per_version() {
            let env = racer_io::Env::host();
            let members = membership(100);
            let source = &members.members()[0].node;
            let health = Rc::new(LinkHealth::on(env.ctx.clock.clone()));
            let paths = Paths::new(health.clone());
            health
                .observe(&NodeId("retired".into()), PeerOutcome::PeerFailure)
                .unwrap();
            paths
                .shortest(members.clone(), source, &budget(&members, 5))
                .unwrap();
            assert_eq!(health.tracked_links(), 0);
            health
                .observe(&NodeId("retired".into()), PeerOutcome::PeerFailure)
                .unwrap();
            paths
                .shortest(members.clone(), source, &budget(&members, 5))
                .unwrap();
            assert_eq!(health.tracked_links(), 1);
        }

        #[test]
        fn a_failed_peer_permit_blocks_the_link() {
            use crate::peer::Outcome;
            let env = racer_io::Env::host();
            let members = membership(100);
            let source = &members.members()[0].node;
            let health = Rc::new(LinkHealth::on(env.ctx.clock.clone()));
            let paths = Paths::new(health.clone());
            let request = budget(&members, 7);
            assert!(paths.shortest(members.clone(), source, &request).is_ok());
            let neighbor = members.members()[7].node.clone();
            let permit = health.acquire(&neighbor).unwrap();
            permit.observe(Outcome::PeerFailure);
            drop(permit);
            assert_eq!(
                paths
                    .shortest(members.clone(), source, &request)
                    .unwrap_err(),
                Error::Unavailable
            );
        }
    }
}
