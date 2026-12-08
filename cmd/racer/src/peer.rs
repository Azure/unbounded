//! Correlated logical requests with monotonic budgets, attempts, and cancellation.
use self::forwarding::Forwarding;
use self::forwarding::VerifiedResponse;
use self::protocol::AuthenticatedRequest;
use self::protocol::PeerRequest;
use self::transport::Transfers;
use crate::error::Error;
use crate::error::Operation;
use crate::error::Result;
use crate::rdma;
use crate::rdma::TransportPlan;
use crate::runtime::RequestScope;
use crate::telemetry::Event;
use crate::telemetry::Metrics;
use crate::telemetry::Observer;
use crate::telemetry::Stage;
use crate::topology::Paths;
use racer_wire::control::MembershipVersion;
use racer_wire::control::NodeId;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

pub mod forwarding;
pub mod protocol;
pub mod server;
pub mod transport;

const STAGES: [(Event, Event); 4] = [
    (Event::PeerPageCheckoutCount, Event::PeerPageCheckoutNs),
    (Event::PeerPageAuthCount, Event::PeerPageAuthNs),
    (Event::PeerPageHeadCount, Event::PeerPageHeadNs),
    (Event::PeerPageBodyCount, Event::PeerPageBodyNs),
];

/// Publish all HTTP Page stages only after verification; censor other outcomes.
pub(crate) struct PageTiming<'a> {
    metrics: &'a Metrics,
    clock: racer_io::Clock,
    active: bool,
    start: Option<Instant>,
    durations: [u64; 4],
    completed: u8,
}
impl<'a> PageTiming<'a> {
    fn new(metrics: &'a Metrics, clock: racer_io::Clock) -> Self {
        Self {
            metrics,
            clock,
            active: false,
            start: None,
            durations: [0; 4],
            completed: 0,
        }
    }
    fn enable(&mut self, request: &PeerRequest, plan: TransportPlan) {
        self.active = matches!(plan, TransportPlan::Http)
            && matches!(request.operation, protocol::Operation::Page { .. });
        self.begin();
    }
    fn begin(&mut self) {
        if self.active {
            self.start = Some(self.clock.now());
        }
    }
    fn end(&mut self, stage: usize) {
        if let Some(start) = self.start.take() {
            self.durations[stage] = self
                .clock
                .now()
                .saturating_duration_since(start)
                .as_nanos()
                .min(u64::MAX as u128) as u64;
            self.completed |= 1 << stage;
        }
    }
    fn success(&mut self, response: &VerifiedResponse) {
        if self.active
            && self.completed == 15
            && matches!(response.response(), protocol::PeerResponse::Page { .. })
        {
            // Concurrent scrapes are not atomic snapshots.
            for ((count, sum), duration) in STAGES.into_iter().zip(self.durations) {
                self.metrics.record(sum, duration);
                self.metrics.record(count, 1);
            }
            self.active = false;
        }
    }
}
impl Drop for PageTiming<'_> {
    fn drop(&mut self) {
        if self.active {
            self.metrics.record(Event::PeerPageCensored, 1);
        }
    }
}
/// Node-wide outbound admission, independent of byte quotas. Each worker
/// enforces an even share ([`Config::per_worker`]) in its own peer health.
#[derive(Clone, Copy)]
pub struct Config {
    pub total: usize,
    pub per_peer: usize,
    /// Longest time between one-slot recoveries of a reduced per-peer limit
    /// after verified successes. A limit also recovers one slot per `limit`
    /// verified completions, about one per round trip.
    pub recovery: Duration,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            total: 4096,
            per_peer: 512,
            recovery: RECOVERY,
        }
    }
}
impl Config {
    pub fn validate(self) -> Result<()> {
        if self.total == 0
            || self.total > 65536
            || self.per_peer == 0
            || self.per_peer > self.total
            || self.recovery.is_zero()
            || self.recovery > Duration::from_secs(60)
        {
            return Err(Error::InvalidConfiguration);
        }
        Ok(())
    }
    /// One of `workers` workers' share of these limits, rounded up.
    pub(crate) fn per_worker(self, workers: usize) -> crate::topology::PeerLimits {
        let workers = workers.max(1);
        crate::topology::PeerLimits {
            total: self.total.div_ceil(workers),
            per_peer: self.per_peer.div_ceil(workers),
            recovery: self.recovery,
        }
    }
}
const RECOVERY: Duration = Duration::from_secs(1);
pub(crate) use crate::topology::PeerOutcome as Outcome;
pub(crate) type Permit = crate::topology::PeerPermit;

/// Worker-local identity and a handle to the sole node-wide incoming registry.
/// Outbound operations route directly from their retained membership lease.
pub struct PeerNetwork {
    pub local: NodeId,
    published: Arc<crate::control::cell::PublicationCell<crate::control::Snapshot>>,
    clock: racer_io::Clock,
}

impl PeerNetwork {
    pub fn new(
        local: NodeId,
        published: Arc<crate::control::cell::PublicationCell<crate::control::Snapshot>>,
        clock: racer_io::Clock,
    ) -> Result<Self> {
        if local.0.is_empty() {
            return Err(Error::InvalidConfiguration);
        }
        Ok(Self {
            local,
            published,
            clock,
        })
    }

    pub fn membership(
        &self,
        version: MembershipVersion,
    ) -> Result<std::sync::Arc<crate::topology::Membership>> {
        self.published
            .resolve(version.0, self.clock.now())?
            .ok_or(Error::IncompatibleMembership)
    }

    /// Membership of the newest accepted publication.
    pub fn current_membership(&self) -> Result<std::sync::Arc<crate::topology::Membership>> {
        Ok(self
            .published
            .current()?
            .ok_or(Error::IncompatibleMembership)?
            .membership
            .clone())
    }

    pub fn endpoint(
        &self,
        membership: &std::sync::Arc<crate::topology::Membership>,
        node: &NodeId,
    ) -> Result<crate::http::Endpoint> {
        membership.position(&self.local)?;
        if !membership.is_neighbor(&self.local, node) {
            return Err(Error::InvalidRequest);
        }
        let member = membership.member(node)?;
        Ok(crate::http::Endpoint::Peer(member.peer_endpoint.clone()))
    }
}

/// Narrow a caller's scope to the authenticated route without creating a new cancellation
/// domain or extending the original deadline.
/// The page that selects an RDMA rail for `operation`, if any. Bodyless page
/// pings have none: they take HTTP and never wait for an RDMA
/// link, window grant, or landing slot before sending.
pub(crate) fn rail_hint(operation: &protocol::Operation) -> Option<crate::model::PageId> {
    match operation {
        protocol::Operation::Page {
            mode: protocol::FetchMode::Ping,
            ..
        } => None,
        protocol::Operation::Page { page, .. } => Some(page.clone()),
        _ => None,
    }
}

pub(crate) fn request_scope(
    request: &protocol::PeerRequest,
    scope: &RequestScope,
) -> Result<RequestScope> {
    scope.check()?;
    if request.route.request != scope.request
        || request.origin.request != scope.request
        || request.route.attempt != request.origin.attempt
    {
        return Err(Error::InvalidRequest);
    }
    let mut narrowed = scope.clone();
    narrowed.deadline.0 = narrowed
        .deadline
        .0
        .min(request.route.deadline.0)
        .min(request.origin.scope().deadline.0);
    narrowed.check()?;
    Ok(narrowed)
}

pub(crate) fn check_membership(
    request: &protocol::PeerRequest,
    membership: &std::sync::Arc<crate::topology::Membership>,
) -> Result<()> {
    if request.route.membership != membership.version {
        return Err(Error::IncompatibleMembership);
    }
    Ok(())
}

/// Production exchange state. Scripted candidate outcomes never enter this
/// type, so transport entry points carry no test-only dispatch.
pub struct NetworkRequester {
    #[cfg(test)]
    outbound_requests: std::cell::Cell<usize>,
    metrics: crate::telemetry::Metrics,
    observer: Observer,
    health: Rc<crate::topology::LinkHealth>,
    paths: Rc<Paths>,
    forwarding: Rc<Forwarding>,
    transfers: Rc<Transfers>,
    network: Rc<PeerNetwork>,
}

/// Concrete candidate requester. Scripted outcomes exist only in unit tests and
/// the subscription interoperability fixture, so cancellation and an adversarial
/// late-success completion fence remain distinct.
#[cfg_attr(
    any(test, feature = "subscription-interop"),
    allow(
        clippy::large_enum_variant,
        reason = "Only the test-only Scripted variant is small; production has one variant"
    )
)]
pub enum Requester {
    Network(NetworkRequester),
    #[cfg(any(test, feature = "subscription-interop"))]
    Scripted {
        request: Box<
            dyn Fn(
                PeerRequest,
                std::sync::Arc<crate::topology::Membership>,
                RequestScope,
            ) -> Operation<'static, VerifiedResponse>,
        >,
        /// Silence state the candidate policy keeps for scripted peers.
        health: Rc<crate::topology::LinkHealth>,
    },
}

impl Requester {
    #[cfg(any(test, feature = "subscription-interop"))]
    pub(crate) fn scripted<T: 'static>(
        clock: racer_io::Clock,
        state: Rc<T>,
        request: for<'a> fn(
            &'a T,
            PeerRequest,
            std::sync::Arc<crate::topology::Membership>,
            &'a RequestScope,
        ) -> Operation<'a, VerifiedResponse>,
    ) -> Rc<Self> {
        Rc::new(Self::Scripted {
            health: Rc::new(crate::topology::LinkHealth::new(
                crate::topology::LINK_HEALTH_CAPACITY,
                clock,
            )),
            request: Box::new(move |r, m, scope| {
                let state = state.clone();
                Box::pin(async move { request(&state, r, m, &scope).await })
            }),
        })
    }

    pub fn new(
        paths: Rc<Paths>,
        forwarding: Rc<Forwarding>,
        transfers: Rc<Transfers>,
        network: Rc<PeerNetwork>,
    ) -> Self {
        Self::Network(NetworkRequester {
            #[cfg(test)]
            outbound_requests: std::cell::Cell::new(0),
            metrics: crate::telemetry::Metrics::default(),
            observer: Observer::default(),
            health: paths.link_health(),
            paths,
            forwarding,
            transfers,
            network,
        })
    }
    pub(crate) fn with_observer(mut self, observer: Observer) -> Self {
        match &mut self {
            Self::Network(network) => network.observer = observer,
            #[cfg(any(test, feature = "subscription-interop"))]
            Self::Scripted { .. } => {}
        }
        self
    }
    pub(crate) fn with_metrics(mut self, metrics: crate::telemetry::Metrics) -> Self {
        match &mut self {
            Self::Network(network) => network.metrics = metrics,
            #[cfg(any(test, feature = "subscription-interop"))]
            Self::Scripted { .. } => {}
        }
        self
    }
    pub fn request<'a>(
        &'a self,
        request: PeerRequest,
        membership: std::sync::Arc<crate::topology::Membership>,
        scope: &'a RequestScope,
    ) -> Operation<'a, VerifiedResponse> {
        match self {
            Self::Network(network) => network.request(request, membership, scope),
            #[cfg(any(test, feature = "subscription-interop"))]
            Self::Scripted {
                request: script, ..
            } => script(request, membership, scope.clone()),
        }
    }
    /// Use this exact lease for the authenticated route; never resolve its version again.
    pub fn exchange<'a>(
        &'a self,
        request: AuthenticatedRequest,
        membership: std::sync::Arc<crate::topology::Membership>,
        scope: &'a RequestScope,
    ) -> Operation<'a, VerifiedResponse> {
        match self {
            Self::Network(network) => network.exchange(request, membership, scope),
            #[cfg(any(test, feature = "subscription-interop"))]
            Self::Scripted { .. } => panic!("scripted candidate cannot exchange opaque envelopes"),
        }
    }
    #[cfg(test)]
    fn outbound_requests(&self) -> usize {
        match self {
            Self::Network(network) => network.outbound_requests.get(),
            Self::Scripted { .. } => panic!("scripted requester has no network attempts"),
        }
    }
    /// This worker's link health (silence included).
    pub(crate) fn link_health(&self) -> Rc<crate::topology::LinkHealth> {
        match self {
            Self::Network(network) => network.health.clone(),
            #[cfg(any(test, feature = "subscription-interop"))]
            Self::Scripted { health, .. } => health.clone(),
        }
    }
}

/// Owned authenticated-envelope exchange. Receiving a authenticated response does not
/// authenticate it: callers must verify it against their retained request
/// binding before use.
///
/// ```no_run
/// use racer::{error::Result, peer::{Requester, server::PeerServer,
///     protocol::{PeerRequest, AuthenticatedRequest, AuthenticatedResponse}, forwarding::VerifiedResponse},
///     runtime::RequestScope, topology::Membership};
/// async fn interfaces(
///     client: &Requester, transport: &Requester, server: &PeerServer,
///     local: PeerRequest, outbound: AuthenticatedRequest,
///     inbound: AuthenticatedRequest, membership: std::sync::Arc<Membership>, scope: &RequestScope,
/// ) -> Result<()> {
///     let verified: VerifiedResponse = client.request(local, membership.clone(), scope).await?;
///     let _wire_response: AuthenticatedResponse = verified.into_authenticated();
///     let _exchange: VerifiedResponse = transport.exchange(outbound, membership, scope).await?;
///     let _dispatch: AuthenticatedResponse = server.dispatch(inbound, scope).await?;
///     Ok(())
/// }
/// ```
impl NetworkRequester {
    /// Authenticate a fresh attempt, exchange the full envelope, then verify the response
    /// using the binding retained from signing. Logical callers retain the proof.
    fn request<'a>(
        &'a self,
        request: PeerRequest,
        membership: std::sync::Arc<crate::topology::Membership>,
        scope: &'a RequestScope,
    ) -> Operation<'a, VerifiedResponse> {
        Box::pin(async move {
            let scope = request_scope(&request, scope)?;
            check_membership(&request, &membership)?;
            // An origin's own recovery ping may use the link to the peer it
            // holds silent; that link is what it tests.
            let ping = matches!(
                request.operation,
                protocol::Operation::Page {
                    mode: protocol::FetchMode::Ping,
                    ..
                }
            );
            let route = self.observer.result(
                Stage::PeerRoute,
                &scope,
                self.paths.shortest_probe(
                    membership.clone(),
                    &self.network.local,
                    &request.route,
                    ping,
                ),
            )?;
            if route.nodes.len() != 2 {
                return Err(Error::Unavailable);
            }
            let (authenticated, _binding) = self.forwarding.authenticate_request(request)?;
            let mut timing = PageTiming::new(&self.metrics, scope.clock().clone());
            let response = self
                .exchange_authenticated(authenticated, membership, &scope, Some(&mut timing))
                .await?;
            // Verified once by `exchange_authenticated` against `binding`.
            let transport::RelayResponse::Complete(response) = response;
            scope.check()?;
            timing.success(&response);
            Ok(response)
        })
    }

    /// Use this exact lease for the authenticated route; never resolve its version again.
    pub fn exchange<'a>(
        &'a self,
        request: AuthenticatedRequest,
        membership: std::sync::Arc<crate::topology::Membership>,
        scope: &'a RequestScope,
    ) -> Operation<'a, VerifiedResponse> {
        Box::pin(async move {
            match self
                .exchange_authenticated(request, membership, scope, None)
                .await?
            {
                transport::RelayResponse::Complete(response) => Ok(response),
            }
        })
    }

    /// Exchange one authenticated envelope, verify its response against the retained
    /// request binding, and attribute link, admission, and silence evidence.
    fn exchange_authenticated<'a>(
        &'a self,
        request: AuthenticatedRequest,
        membership: std::sync::Arc<crate::topology::Membership>,
        scope: &'a RequestScope,
        timing: Option<&'a mut PageTiming<'_>>,
    ) -> Operation<'a, transport::VerifiedExchange> {
        Box::pin(async move {
            #[cfg(test)]
            self.outbound_requests.set(self.outbound_requests.get() + 1);
            let scope = request_scope(&request.request, scope)?;
            check_membership(&request.request, &membership)?;
            let budget = &request.request.route;
            let next = peer_wire::receiver(&request.authentication.original.head)?;
            if next != budget.destination {
                return Err(Error::InvalidRequest);
            }
            // The signature names the receiver. Never resend this envelope
            // elsewhere after signing, even if link health changes.
            let endpoint = self.network.endpoint(&membership, &next)?;
            // The hint chooses a candidate rail, never the provider's page order.
            // The sender validates the actual selected page against that rail and
            // falls back to HTTP before exporting a window when they disagree.
            let rail_hint = rail_hint(&request.request.operation);
            let plan = if let Some(page) = &rail_hint {
                // Routes are direct: the authenticated receiver is the only hop.
                let route = crate::topology::Route {
                    membership: membership.clone(),
                    nodes: vec![self.network.local.clone(), next.clone()],
                };
                rdma::select_hop(&route, page, &self.network.local, &next)?
            } else {
                crate::rdma::TransportPlan::Http
            };
            if plan == crate::rdma::TransportPlan::Http
                && let Some(page) = &rail_hint
                && let Some(reason) =
                    crate::rdma::http_plan_reason(&membership, page, &self.network.local, &next)
            {
                self.metrics.record(reason.event(), 1);
            }
            // This sender learns whether the destination answers.
            let last_page = match &request.request.operation {
                protocol::Operation::Page { page, .. } => Some(page.clone()),
                _ => None,
            };
            let permit = Rc::new(self.health.acquire(&next)?);
            let sent = scope.clock().now();
            let binding = self.forwarding.outbound_binding(&request)?;
            let socket_failure = Rc::new(std::cell::Cell::new(false));
            let response = self
                .transfers
                .exchange_timed(
                    endpoint,
                    request,
                    plan,
                    Some(membership.clone()),
                    Some(permit.clone()),
                    socket_failure.clone(),
                    timing,
                    &scope,
                )
                .await;
            // Receiving a authenticated envelope is not proof. Recover only after the
            // complete reverse chain and original request binding are verified.
            let response = match response {
                Ok(transport::RelayResponse::Complete(response)) => {
                    let verified = scope
                        .check()
                        .and_then(|()| self.forwarding.verify_response(response, &binding))
                        .and_then(|verified| {
                            scope.check()?;
                            Ok(verified)
                        })
                        .map(transport::RelayResponse::Complete);
                    self.observer.result(Stage::PeerVerify, &scope, verified)
                }
                Err(error) => Err(error),
            };
            use racer_core::route;
            let exchange = match &response {
                Ok(transport::RelayResponse::Complete(response)) => route::Exchange::Complete {
                    overloaded: matches!(response.response(), protocol::PeerResponse::Overloaded),
                },
                Err(error) => route::Exchange::Failed {
                    fault: error.fault(),
                    socket_failure: socket_failure.get(),
                },
            };
            // Unavailable/deadline/protocol errors can arise locally or at a
            // downstream node. Do not blame an immediate peer without evidence.
            let (outcome, silence) = route::exchange_evidence(exchange);
            // A downstream overload is not attributable to the immediate peer.
            permit.observe(outcome);
            if let Some(page) = last_page {
                match silence {
                    Some(true) => self.health.silence_answered(&next),
                    // `CandidatePolicy::poll_pings` sends the ping.
                    Some(false) => {
                        let _ = self.health.silence_timed_out(
                            &next,
                            page,
                            sent,
                            racer_core::liveness::LINK_TIMEOUTS,
                        );
                    }
                    None => {}
                }
            }
            drop(membership);
            response
        })
    }
}

#[cfg(test)]
pub(crate) mod tests;
