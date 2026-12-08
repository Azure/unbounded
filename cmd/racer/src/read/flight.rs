//! Worker-owned singleflight keyed exactly by page identity, with bounded waiters.
//!
//! Lifecycle contract:
//! - the first caller for a page starts its flight and receives the [`FlightLeader`], the sole
//!   completion capability; later callers join as [`FlightWaiter`]s and share its result.
//! - the leader's driver owns the work and its resources until it publishes or fails. Finishing
//!   removes the entry before any waiter is notified, so a later caller starts a new flight.
//! - a failure specific to the leader (its rejected credentials, its cancellation or deadline)
//!   reaches every waiter; a waiter with its own live scope and budget retries.
//! - dropping a waiter detaches only that caller. The driver is told to stop once no waiter
//!   remains, but the entry stays until the driver finishes.
//!
//! A waiter's deadline and cancellation are its own; neither ends the shared work.

use crate::admission::AdmissionPolicy;
use crate::admission::ResourceClass;
use crate::error::Error;
use crate::error::Result;
use crate::memory::AcquiredPage;
use crate::model::PageId;
use crate::runtime::RequestScope;
use crate::security::OriginContext;
use futures::FutureExt;
use futures::channel::oneshot;
use futures::future::{LocalBoxFuture, Shared};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::future::poll_fn;
use std::pin::Pin;
use std::rc::Rc;
use std::task::Context;
use std::task::Poll;
use std::task::Waker;
use std::time::Instant;

/// What a flight shares with every waiter.
pub type FlightResult = Result<AcquiredPage>;

type Receiver = Shared<LocalBoxFuture<'static, FlightResult>>;

#[cfg(not(any(test, feature = "dst")))]
type FlightHashState = std::collections::hash_map::RandomState;
#[cfg(any(test, feature = "dst"))]
type FlightHashState = crate::runtime::HashState;

/// Local cap in addition to shared admission quotas.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FlightLimits {
    /// Waiters one flight admits; past it a join fails [`Error::FlightFull`].
    pub waiters_per_flight: usize,
}

pub struct Flights {
    /// This worker's detached driver queue, polled during flight turns.
    drivers: Rc<crate::drivers::DriverQueue>,

    pub(super) admission: Rc<flow_control::Quotas<AdmissionPolicy>>,

    availability: Rc<crate::control::Availability>,

    limits: FlightLimits,

    entries: RefCell<HashMap<PageId, Entry, FlightHashState>>,

    next_entry: Cell<u64>,

    stopping: Cell<bool>,

    drain: RefCell<Option<Waker>>,

    waiting: racer_io::xthread::offload::AdmissionQueue<PageId>,

    /// Wakes parked admission waiters and acquisitions at their deadlines.
    timers: Rc<crate::runtime::Reactor>,

    capacity_wake: CapacityWake,

    /// Flight ages, budget gates, and driver diagnostics.
    clock: racer_io::Clock,
}

/// One running flight.
struct Entry {
    id: u64,

    receiver: Receiver,

    waiters: usize,

    created: Instant,

    diagnostic: Option<DriverDiagnostic>,

    /// Driver to wake when the last waiter detaches or the table stops.
    driver_waker: Option<Waker>,

    _reservation: FlightCharge,
}

/// The current FIFO head alone owns this notification.
type CapacityWake = Rc<RefCell<Option<(u64, Waker)>>>;

/// Retire only this ticket's wake before its queue guard can wake a successor.
struct AdmissionTicket<'a> {
    ticket: Option<racer_io::xthread::offload::CapacityWaiter<'a, PageId>>,

    wake: CapacityWake,

    flights: &'a Flights,
}

impl Drop for AdmissionTicket<'_> {
    fn drop(&mut self) {
        let retired = {
            let mut wake = self.wake.borrow_mut();
            if wake
                .as_ref()
                .is_some_and(|(id, _)| *id == self.ticket.as_ref().unwrap().sequence())
            {
                wake.take()
            } else {
                None
            }
        };
        drop(retired);
        drop(self.ticket.take());
        self.flights.notify_drain();
    }
}

/// Return real Flight credit before notifying the local admission head.
pub(super) struct FlightCharge {
    charge: Option<flow_control::Charge<AdmissionPolicy>>,

    wake: CapacityWake,
}

impl Drop for FlightCharge {
    fn drop(&mut self) {
        drop(self.charge.take());
        let wake = self.wake.borrow_mut().take();
        if let Some((_, wake)) = wake {
            wake.wake();
        }
    }
}

/// Original acquisition budget; the rule lives in racer-core.
/// ```compile_fail
/// use racer::read::flight::AcquisitionBudget;
/// fn duplicate(budget: AcquisitionBudget) { let _other = budget.clone(); }
/// ```
pub use racer_core::read::AcquisitionBudget;

/// Lifecycle of a sampled flight.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FlightState {
    Acquiring,
}

/// Sole completion capability of one flight. Dropping it unfinished fails the flight
/// [`Error::Canceled`]; resources it retains are released before waiters are notified.
/// ```compile_fail
/// use racer::read::flight::FlightLeader;
/// fn duplicate(leader: FlightLeader) { let _other = leader.clone(); }
/// ```
pub struct FlightLeader {
    flights: Rc<Flights>,
    page: PageId,
    entry: u64,
    send: Option<oneshot::Sender<FlightResult>>,
    retained: Option<Retained>,
}

/// Resources a running driver holds until it finishes.
struct Retained {
    _resources: crate::telemetry::primitives::Lease,
    _reservation: flow_control::Charge<AdmissionPolicy>,
}

/// One caller attached to a flight. It owns its waiter charge and its own deadline.
pub struct FlightWaiter {
    flights: Rc<Flights>,
    page: PageId,
    entry: u64,
    receiver: Receiver,
    scope: RequestScope,
    cancellation: racer_io::CancelWait,
    expiry: Option<racer_io::ring::Sleep>,
    _reservation: flow_control::Charge<AdmissionPolicy>,
}

/// Result of an acquisition join.
pub enum Joined {
    /// A new flight: drive it with the leader, and wait on it like any other caller.
    Lead(FlightLeader, FlightWaiter),
    /// An existing flight to wait for.
    Waiter(FlightWaiter),
}

/// Whether a waiter that did not lead may retry after its flight failed with `error`
/// ([`racer_core::read::leader_failure`]).
pub fn leader_failure(error: Error) -> bool {
    racer_core::read::Error::try_from(error).is_ok_and(racer_core::read::leader_failure)
}

/// Driver-owned call boundary, not a backend execution state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DriverStage {
    /// Driver handoff has occurred, but no observed call has started.
    Starting,
    /// No instrumented call is active; synchronous admission or bookkeeping may run.
    BetweenCalls,
    /// Store read call, including allocation and reclamation inside that call.
    DiskReadCall,
    /// Serial decrypt call, including admission and completion delivery.
    DecryptCall,
    /// Serial tag check call, including admission and completion delivery.
    TagCheckCall,
    /// Composite candidate work, including nested validation.
    CandidateCompositeCall,
    /// Plaintext reservation and bounded reclamation.
    PlaintextReclaim,
    /// Origin call, not evidence that network I/O has been submitted.
    OriginCall,
    /// Serial encrypt call, including admission and completion delivery.
    EncryptCall,
    /// Publication, including metadata-owner calls.
    PublishCall,
    /// Driver observed an outcome; resource destruction and fences can remain.
    WorkReturned,
}

/// One generation's scalar observation, allocated once at driver handoff.
#[derive(Clone)]
pub(super) struct DriverDiagnostic(Rc<std::cell::Cell<DriverObservation>>, racer_io::Clock);

/// Facts observed by this driver only, never inferred from lifecycle state.
#[derive(Clone, Copy)]
struct DriverObservation {
    stage: DriverStage,

    since: Instant,

    cancel_seen: Option<Instant>,

    abandoned: bool,
}

/// A serial call resets its label even on error or future destruction.
pub(super) struct DriverCall<'a> {
    diagnostic: &'a DriverDiagnostic,

    stage: DriverStage,
}

impl Drop for DriverCall<'_> {
    fn drop(&mut self) {
        if self.diagnostic.0.get().stage == self.stage {
            self.diagnostic.set(DriverStage::BetweenCalls);
        }
    }
}

/// Driver destruction is abandonment unless an outcome was observed.
pub(super) struct DriverLifetime(Option<DriverDiagnostic>);

impl Drop for DriverLifetime {
    fn drop(&mut self) {
        if let Some(diagnostic) = &self.0 {
            let mut state = diagnostic.0.get();
            if state.stage != DriverStage::WorkReturned {
                state.abandoned = true;
                diagnostic.0.set(state);
            }
        }
    }
}

impl DriverDiagnostic {
    /// Record only an actual call transition, never a poll or inferred backend phase.
    pub(super) fn set(&self, stage: DriverStage) {
        let mut state = self.0.get();
        state.stage = stage;
        state.since = self.1.now();
        self.0.set(state);
    }

    /// Scope a serial call without allocations, table borrows, or resource actions.
    pub(super) fn call(&self, stage: DriverStage) -> DriverCall<'_> {
        self.set(stage);
        DriverCall {
            diagnostic: self,
            stage,
        }
    }

    /// Latch the first observed request to cancel this driver's owned scope.
    pub(super) fn cancellation_seen(&self) {
        let mut state = self.0.get();
        state.cancel_seen.get_or_insert_with(|| self.1.now());
        self.0.set(state);
    }

    /// Own only diagnostic state until detached driver destruction.
    pub(super) fn lifetime(diagnostic: Option<Self>) -> DriverLifetime {
        DriverLifetime(diagnostic)
    }
}
impl FlightLeader {
    pub fn page(&self) -> &PageId {
        &self.page
    }

    /// Retain the driver's resources before it submits work; they are released when the flight
    /// finishes, before waiters are notified.
    pub(crate) fn retain(&mut self, resources: crate::telemetry::primitives::Lease) -> Result<()> {
        let reservation = self.flights.admission.reserve(
            Some(&self.page.version.object.cache),
            ResourceClass::ControlProgress,
            1,
        )?;
        self.retained = Some(Retained {
            _resources: resources,
            _reservation: reservation,
        });
        Ok(())
    }

    /// A fresh diagnostic generation for this flight's driver.
    pub(super) fn diagnostic(&self) -> DriverDiagnostic {
        let diagnostic = DriverDiagnostic(
            Rc::new(Cell::new(DriverObservation {
                stage: DriverStage::Starting,
                since: self.flights.clock.now(),
                cancel_seen: None,
                abandoned: false,
            })),
            self.flights.clock.clone(),
        );
        if let Some(entry) = self.flights.entries.borrow_mut().get_mut(&self.page)
            && entry.id == self.entry
        {
            entry.diagnostic = Some(diagnostic.clone());
        }
        diagnostic
    }

    /// Whether the work is no longer wanted: no waiter remains, or the table is stopping.
    /// Registers `cx` to be woken when that changes.
    pub(crate) fn poll_unwanted(&self, cx: &mut Context<'_>) -> bool {
        if self.flights.stopping.get() {
            return true;
        }
        let mut entries = self.flights.entries.borrow_mut();
        let Some(entry) = entries.get_mut(&self.page).filter(|e| e.id == self.entry) else {
            return true;
        };
        if entry.waiters == 0 {
            return true;
        }
        let retired = match &mut entry.driver_waker {
            Some(current) if current.will_wake(cx.waker()) => None,
            slot => slot.replace(cx.waker().clone()),
        };
        drop(entries);
        drop(retired);
        false
    }

    /// Share a validated page with every waiter.
    pub fn publish(mut self, page: AcquiredPage) -> Result<()> {
        if let Err(error) = page.validate_for(&self.page) {
            self.finish(Err(error));
            return Err(error);
        }
        self.finish(Ok(page));
        Ok(())
    }

    /// Fail the flight for every waiter.
    pub fn fail(mut self, error: Error) {
        self.finish(Err(error));
    }

    fn finish(&mut self, result: FlightResult) {
        let Some(send) = self.send.take() else {
            return;
        };
        drop(self.retained.take());
        let removed = {
            let mut entries = self.flights.entries.borrow_mut();
            if entries.get(&self.page).is_some_and(|e| e.id == self.entry) {
                entries.remove(&self.page)
            } else {
                None
            }
        };
        // Charges and the last receiver may reenter the table.
        drop(removed);
        let _ = send.send(result);
        self.flights.notify_drain();
    }
}

impl Drop for FlightLeader {
    fn drop(&mut self) {
        self.finish(Err(Error::Canceled));
    }
}

impl FlightWaiter {
    /// The flight's result, or this caller's own cancellation or deadline.
    pub async fn wait(&mut self) -> FlightResult {
        if self.expiry.is_none() {
            self.expiry = Some(self.flights.timers.timer(self.scope.deadline.0)?);
        }
        poll_fn(|cx| {
            self.cancellation.register(cx.waker());
            if let Some(expiry) = &mut self.expiry {
                let _ = Pin::new(expiry).poll(cx);
            }
            self.scope.check()?;
            self.flights.drivers.poll(cx, 64);
            self.receiver.poll_unpin(cx)
        })
        .await
    }

    /// The flight's result regardless of this caller's scope: wait for the driver to finish.
    pub async fn settled(&mut self) -> FlightResult {
        poll_fn(|cx| {
            self.flights.drivers.poll(cx, 64);
            self.receiver.poll_unpin(cx)
        })
        .await
    }
}

impl Drop for FlightWaiter {
    fn drop(&mut self) {
        let wake = {
            let mut entries = self.flights.entries.borrow_mut();
            match entries.get_mut(&self.page).filter(|e| e.id == self.entry) {
                Some(entry) => {
                    entry.waiters -= 1;
                    if entry.waiters == 0 {
                        entry.driver_waker.take()
                    } else {
                        None
                    }
                }
                None => None,
            }
        };
        if let Some(wake) = wake {
            wake.wake();
        }
    }
}

impl Flights {
    /// The flights' clock.
    pub(crate) fn clock(&self) -> &racer_io::Clock {
        &self.clock
    }

    pub fn new(
        admission: Rc<flow_control::Quotas<AdmissionPolicy>>,
        availability: Rc<crate::control::Availability>,
        clock: racer_io::Clock,
        drivers: Rc<crate::drivers::DriverQueue>,
        timers: Rc<crate::runtime::Reactor>,
    ) -> Self {
        let limits = FlightLimits {
            waiters_per_flight: admission.policy().limits().waiters_per_flight.get(),
        };
        Self {
            drivers,
            admission: admission.clone(),
            availability,
            limits,
            entries: RefCell::new(HashMap::with_hasher(FlightHashState::default())),
            next_entry: Cell::new(0),
            stopping: Cell::new(false),
            drain: RefCell::new(None),
            waiting: racer_io::xthread::offload::AdmissionQueue::new(
                admission.policy().limits().queue_entries,
            ),
            timers,
            capacity_wake: Rc::default(),
            clock,
        }
    }

    pub fn with_limits(
        admission: Rc<flow_control::Quotas<AdmissionPolicy>>,
        availability: Rc<crate::control::Availability>,
        limits: FlightLimits,
        clock: racer_io::Clock,
        drivers: Rc<crate::drivers::DriverQueue>,
        timers: Rc<crate::runtime::Reactor>,
    ) -> Result<Self> {
        if limits.waiters_per_flight == 0 {
            return Err(Error::InvalidConfiguration);
        }
        let mut flights = Self::new(admission, availability, clock, drivers, timers);
        flights.limits = limits;
        Ok(flights)
    }

    /// Only new registrations consult current admission. Existing waiters keep their result,
    /// even after its key is retired.
    fn admit_join(&self, page: &PageId) -> Result<()> {
        if !self.availability.cache(&page.version.object.cache) {
            return Err(Error::Unavailable);
        }
        Ok(())
    }

    /// Admit a new follower of shared local plaintext work with the same current
    /// cache and source-key checks as flight registration. Callers admitted
    /// before a key retirement keep their completion rights.
    pub(super) fn admit_local(
        &self,
        page: &PageId,
        key: Option<racer_wire::control::KeyId>,
    ) -> Result<()> {
        let cache = &page.version.object.cache;
        if !self.availability.cache(cache) {
            return Err(Error::Unavailable);
        }
        if key.is_some_and(|key| !self.availability.page(cache, key)) {
            return Err(Error::MissingKey);
        }
        Ok(())
    }

    /// Whether `page` has an acquisition running on this worker, so a new waiter would join it.
    pub(crate) fn acquiring(&self, page: &PageId) -> bool {
        self.entries.borrow().contains_key(page)
    }

    /// Validate context.object against page.version.object before registration. Join the
    /// running flight of `page`, or start one when the budget can act. Context and header
    /// differences do not split page identity.
    pub fn join(
        self: &Rc<Self>,
        page: PageId,
        context: &OriginContext,
        scope: &RequestScope,
        budget: &AcquisitionBudget,
    ) -> Result<Joined> {
        validate_context(&page, context)?;
        scope.check()?;
        if self.stopping.get() {
            return Err(Error::Canceled);
        }
        if !self.acquiring(&page) {
            self.start_gate(budget)?;
            if !self.waiting.is_empty() {
                self.wait_event(
                    scope,
                    &page,
                    false,
                    crate::telemetry::WaitGate::Queued,
                    None,
                    Error::Overloaded,
                );
                return Err(Error::Overloaded);
            }
        }
        self.join_prepared(page, scope, budget, None, None)
    }

    /// A new flight needs a budget that can still act.
    fn start_gate(&self, budget: &AcquisitionBudget) -> Result<()> {
        if self.clock.now() >= budget.deadline() {
            return Err(Error::DeadlineExceeded);
        }
        if budget.remaining_attempts() == 0 {
            return Err(Error::Unavailable);
        }
        Ok(())
    }

    /// Join with credits already owned by a bounded admission ticket.
    fn join_prepared(
        self: &Rc<Self>,
        page: PageId,
        scope: &RequestScope,
        budget: &AcquisitionBudget,
        prepared_waiter: Option<flow_control::Charge<AdmissionPolicy>>,
        prepared_flight: Option<FlightCharge>,
    ) -> Result<Joined> {
        scope.check()?;
        if self.stopping.get() {
            return Err(Error::Canceled);
        }
        self.admit_join(&page)?;
        let existing = self.acquiring(&page);
        if existing {
            self.waiter_cap(&page, scope, false)?;
        } else {
            self.start_gate(budget)?;
        }
        let reservation = match prepared_waiter {
            Some(reservation) => reservation,
            None => self.reserve_waiter(&page, scope, false)?,
        };
        if existing {
            let waiter = self.attach(&page, scope, reservation)?;
            return Ok(Joined::Waiter(waiter));
        }
        let flight = match prepared_flight {
            Some(flight) => flight,
            None => self.reserve_flight(&page, scope, false)?,
        };
        let (leader, waiter) = self.start(page.clone(), scope, reservation, flight)?;
        self.waiting.wake_if(
            self.admission.policy().limits().queue_entries.get(),
            |waiting| waiting == &page,
        );
        Ok(Joined::Lead(leader, waiter))
    }

    /// `FlightFull` once `page`'s flight holds its waiter cap.
    fn waiter_cap(&self, page: &PageId, scope: &RequestScope, copy: bool) -> Result<()> {
        let waiters = self.entries.borrow().get(page).map_or(0, |e| e.waiters);
        if waiters < self.limits.waiters_per_flight {
            return Ok(());
        }
        self.admission.policy().observer().gate_rejection(
            scope,
            Some(page.number.0),
            crate::telemetry::GateFacts::Join {
                gate: crate::telemetry::JoinGate::WaiterCap,
                copy,
                used: Some(waiters),
                limit: Some(self.limits.waiters_per_flight),
                detail: None,
            },
        );
        Err(Error::FlightFull)
    }

    fn reserve_waiter(
        &self,
        page: &PageId,
        scope: &RequestScope,
        copy: bool,
    ) -> Result<flow_control::Charge<AdmissionPolicy>> {
        self.reserve_gated(page, scope, copy, ResourceClass::Waiter)
    }

    fn reserve_flight(
        &self,
        page: &PageId,
        scope: &RequestScope,
        copy: bool,
    ) -> Result<FlightCharge> {
        self.reserve_gated(page, scope, copy, ResourceClass::Flight)
            .map(|charge| self.flight_charge(charge))
    }

    /// Reserve one `class` credit, reporting a quota rejection.
    fn reserve_gated(
        &self,
        page: &PageId,
        scope: &RequestScope,
        copy: bool,
        class: ResourceClass,
    ) -> Result<flow_control::Charge<AdmissionPolicy>> {
        let (result, detail) = crate::admission::capture_rejection(&self.admission, || {
            self.admission
                .reserve(Some(&page.version.object.cache), class, 1)
                .map_err(Error::from)
        });
        if matches!(result, Err(Error::Overloaded)) {
            let gate = if class == ResourceClass::Flight {
                crate::telemetry::JoinGate::FlightQuota
            } else {
                crate::telemetry::JoinGate::WaiterQuota
            };
            self.admission.policy().observer().gate_rejection(
                scope,
                Some(page.number.0),
                crate::telemetry::GateFacts::Join {
                    gate,
                    copy,
                    used: None,
                    limit: None,
                    detail,
                },
            );
        }
        result
    }

    /// Insert a new flight for `page` and attach its first waiter.
    fn start(
        self: &Rc<Self>,
        page: PageId,
        scope: &RequestScope,
        reservation: flow_control::Charge<AdmissionPolicy>,
        flight: FlightCharge,
    ) -> Result<(FlightLeader, FlightWaiter)> {
        let id = self.next_entry.get();
        self.next_entry.set(id + 1);
        let (send, receive) = oneshot::channel();
        let receiver = async move { receive.await.unwrap_or(Err(Error::Canceled)) }
            .boxed_local()
            .shared();
        let entry = Entry {
            id,
            receiver,
            waiters: 0,
            created: self.clock.now(),
            diagnostic: None,
            driver_waker: None,
            _reservation: flight,
        };
        self.entries.borrow_mut().insert(page.clone(), entry);
        let leader = FlightLeader {
            flights: self.clone(),
            page: page.clone(),
            entry: id,
            send: Some(send),
            retained: None,
        };
        let waiter = self.attach(&page, scope, reservation)?;
        Ok((leader, waiter))
    }

    /// Attach a waiter to `page`'s running flight.
    fn attach(
        self: &Rc<Self>,
        page: &PageId,
        scope: &RequestScope,
        reservation: flow_control::Charge<AdmissionPolicy>,
    ) -> Result<FlightWaiter> {
        let cancellation = scope.cancellation.subscribe()?;
        let mut entries = self.entries.borrow_mut();
        let entry = entries.get_mut(page).ok_or(Error::StaleFlight)?;
        entry.waiters += 1;
        Ok(FlightWaiter {
            flights: self.clone(),
            page: page.clone(),
            entry: entry.id,
            receiver: entry.receiver.clone(),
            scope: scope.clone(),
            cancellation,
            expiry: None,
            _reservation: reservation,
        })
    }

    /// Wait only for new-flight capacity, never for another resource class.
    pub(crate) async fn join_wait(
        self: &Rc<Self>,
        page: PageId,
        context: &OriginContext,
        scope: &RequestScope,
        budget: &AcquisitionBudget,
    ) -> Result<Joined> {
        validate_context(&page, context)?;
        scope.check()?;
        if self.acquiring(&page) {
            return self.join(page, context, scope, budget);
        }
        if self.stopping.get() {
            return Err(Error::Canceled);
        }
        self.admit_join(&page)?;
        self.start_gate(budget)?;
        if self.waiting.is_empty()
            && self
                .admission
                .reclamation(&page.version.object.cache, ResourceClass::Flight, 1)
                .is_none()
        {
            return self.join(page, context, scope, budget);
        }
        let cutoff = self.clock.now() + std::time::Duration::from_millis(100);
        let deadline = cutoff.min(scope.deadline.0).min(budget.deadline());
        let reservation = self.reserve_waiter(&page, scope, false)?;
        let cancellation = scope.cancellation.subscribe()?;
        let mut expiry = self.timers.timer(deadline)?;
        let mut ticket: Option<AdmissionTicket<'_>> = None;
        let mut reason = crate::telemetry::WaitGate::AdmissionFailed;
        let mut cause = None;
        let mut expiry_snapshot = None;
        let flight = poll_fn(|cx| {
            cancellation.register(cx.waker());
            let _ = Pin::new(&mut expiry).poll(cx);
            if let Err(error) = scope.check() {
                reason = if error == Error::Canceled {
                    crate::telemetry::WaitGate::Canceled
                } else {
                    crate::telemetry::WaitGate::ScopeDeadline
                };
                return Poll::Ready(Err(error));
            }
            let now = self.clock.now();
            if now >= budget.deadline() {
                reason = crate::telemetry::WaitGate::BudgetDeadline;
                return Poll::Ready(Err(Error::DeadlineExceeded));
            }
            if now >= cutoff {
                reason = crate::telemetry::WaitGate::AllowanceExpired;
                expiry_snapshot = Some(self.expiry_snapshot(now, cutoff, ticket.as_ref()));
                return Poll::Ready(Err(Error::Overloaded));
            }
            if self.stopping.get() {
                reason = crate::telemetry::WaitGate::Canceled;
                return Poll::Ready(Err(Error::Canceled));
            }
            self.admit_join(&page)?;
            if self.acquiring(&page) {
                return Poll::Ready(Ok(None));
            }
            if budget.remaining_attempts() == 0 {
                return Poll::Ready(Err(Error::Unavailable));
            }
            if ticket.is_none() {
                let entered = match self.waiting.enter(page.clone(), self.clock.now(), cx) {
                    Ok(ticket) => ticket,
                    Err(error) => {
                        reason = if error == racer_io::Error::Overloaded {
                            crate::telemetry::WaitGate::QueueFull
                        } else {
                            crate::telemetry::WaitGate::QueueAdmissionRejected
                        };
                        return Poll::Ready(Err(error.into()));
                    }
                };
                ticket = Some(AdmissionTicket {
                    ticket: Some(entered),
                    wake: self.capacity_wake.clone(),
                    flights: self,
                });
            }
            let ticket = ticket.as_ref().unwrap().ticket.as_ref().unwrap();
            ticket.poll(cx, |cx| {
                let wake = cx.waker().clone();
                let old = self
                    .capacity_wake
                    .borrow_mut()
                    .replace((ticket.sequence(), wake));
                drop(old);
                if self
                    .admission
                    .reclamation(&page.version.object.cache, ResourceClass::Flight, 1)
                    .is_some()
                {
                    cause = Some(crate::telemetry::JoinGate::FlightQuota);
                    return Poll::Pending;
                }
                let (result, detail) = crate::admission::capture_rejection(&self.admission, || {
                    self.admission
                        .reserve(Some(&page.version.object.cache), ResourceClass::Flight, 1)
                        .map_err(Error::from)
                });
                match result {
                    Ok(charge) => Poll::Ready(Ok(Some(self.flight_charge(charge)))),
                    Err(Error::Overloaded)
                        if matches!(
                            detail,
                            Some(crate::telemetry::Detail::Resource {
                                class: ResourceClass::Flight,
                                ..
                            })
                        ) =>
                    {
                        cause = Some(crate::telemetry::JoinGate::FlightQuota);
                        Poll::Pending
                    }
                    Err(error) => Poll::Ready(Err(error)),
                }
            })
        })
        .await;
        if let Some(snapshot) = expiry_snapshot {
            self.admission
                .policy()
                .observer()
                .flight_expiry(scope, page.number.0, snapshot);
        }
        let flight = flight
            .inspect_err(|error| self.wait_event(scope, &page, false, reason, cause, *error))?;
        drop((expiry, cancellation));
        let result = self.join_prepared(page, scope, budget, Some(reservation), flight);
        drop(ticket);
        result
    }

    /// Attach a worker-local release notification to a real Flight charge.
    fn flight_charge(&self, charge: flow_control::Charge<AdmissionPolicy>) -> FlightCharge {
        FlightCharge {
            charge: Some(charge),
            wake: self.capacity_wake.clone(),
        }
    }

    /// Freeze local facts before ticket cleanup; quota counters are separate samples.
    fn expiry_snapshot(
        &self,
        now: Instant,
        cutoff: Instant,
        ticket: Option<&AdmissionTicket<'_>>,
    ) -> crate::telemetry::FlightExpiry {
        let age =
            |at| u64::try_from(now.saturating_duration_since(at).as_micros()).unwrap_or(u64::MAX);
        let queue = self.waiting.snapshot(now);
        let ticket = ticket.and_then(|ticket| ticket.ticket.as_ref());
        let entries = self.entries.borrow();
        let mut sampled: Vec<&Entry> = entries.values().collect();
        sampled.sort_unstable_by_key(|entry| entry.id);
        let mut sampled = sampled.into_iter();
        let entries_sample = std::array::from_fn(|_| {
            sampled.next().map(|entry| {
                let observation = entry.diagnostic.as_ref().map(|d| d.0.get());
                crate::telemetry::FlightExpiryEntry {
                    age_us: age(entry.created),
                    lifecycle: FlightState::Acquiring,
                    stage: observation.map(|o| o.stage),
                    stage_age_us: observation.map(|o| age(o.since)),
                    cancel_request_seen_age_us: observation.and_then(|o| o.cancel_seen.map(age)),
                    driver_abandoned: observation.is_some_and(|o| o.abandoned),
                    waiters: entry.waiters,
                    operations: 1,
                    completing: 0,
                }
            })
        });
        crate::telemetry::FlightExpiry {
            observed_unix_ms: crate::telemetry::timestamp(&self.clock, now),
            overshoot_us: age(cutoff),
            queue,
            caller_head: ticket.map(|ticket| Some(ticket.sequence()) == queue.head),
            caller_age_us: ticket.map(|ticket| age(ticket.entered())),
            total: entries.len(),
            entry_limit: self.admission.limit(ResourceClass::Flight),
            flight_used: self.admission.used(ResourceClass::Flight),
            flight_limit: self.admission.limit(ResourceClass::Flight),
            waiter_used: self.admission.used(ResourceClass::Waiter),
            waiter_limit: self.admission.limit(ResourceClass::Waiter),
            entries: entries_sample,
        }
    }

    /// Inspect the same immutable facts without fabricating a queued ticket.
    #[cfg(test)]
    pub(super) fn expiry_snapshot_without_ticket(
        &self,
        now: Instant,
    ) -> crate::telemetry::FlightExpiry {
        self.expiry_snapshot(now, now, None)
    }

    /// Inspect admission ownership in lifecycle regressions.
    #[cfg(test)]
    pub(super) fn admission_state(&self) -> (usize, usize, bool) {
        (
            self.waiting.len(),
            self.timers.timers(),
            self.capacity_wake.borrow().is_some(),
        )
    }

    /// Running flights.
    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.entries.borrow().len()
    }

    /// Private disk copies fail promptly rather than taking credit ahead of queued reads.
    pub(super) fn reserve_copy_flight(
        &self,
        page: &PageId,
        scope: &RequestScope,
    ) -> Result<FlightCharge> {
        scope.check()?;
        if !self.waiting.is_empty() {
            self.wait_event(
                scope,
                page,
                true,
                crate::telemetry::WaitGate::Queued,
                None,
                Error::Overloaded,
            );
            return Err(Error::Overloaded);
        }
        self.reserve_flight(page, scope, true)
    }

    /// Report one terminal admission outcome, not a fresh capacity measurement.
    fn wait_event(
        &self,
        scope: &RequestScope,
        page: &PageId,
        copy: bool,
        reason: crate::telemetry::WaitGate,
        cause: Option<crate::telemetry::JoinGate>,
        error: Error,
    ) {
        self.admission.policy().observer().gate_rejection(
            scope,
            Some(page.number.0),
            crate::telemetry::GateFacts::Wait {
                reason,
                copy,
                cause,
                error,
            },
        );
    }

    /// Wait on `page`'s running flight without the right to start one. `None` when no flight
    /// runs.
    pub fn join_copy(
        self: &Rc<Self>,
        page: &PageId,
        scope: &RequestScope,
    ) -> Result<Option<FlightWaiter>> {
        scope.check()?;
        if self.stopping.get() {
            return Err(Error::Canceled);
        }
        if !self.acquiring(page) || self.admit_join(page).is_err() {
            return Ok(None);
        }
        self.waiter_cap(page, scope, true)?;
        let reservation = self.reserve_waiter(page, scope, true)?;
        self.attach(page, scope, reservation).map(Some)
    }

    /// I/O worker lifecycle hook, called even with no remaining request futures.
    pub fn poll_budgeted(&self, work_budget: usize) -> Result<()> {
        self.poll_with_context(
            &mut Context::from_waker(futures::task::noop_waker_ref()),
            work_budget,
        )
    }

    /// This worker's detached driver queue.
    #[cfg(test)]
    pub(crate) fn drivers(&self) -> &Rc<crate::drivers::DriverQueue> {
        &self.drivers
    }

    /// Reactor-facing variant registers its real waker with owned drivers. Waiter and admission
    /// deadlines wake through the worker reactor's timers.
    pub fn poll_with_context(&self, cx: &mut Context<'_>, work_budget: usize) -> Result<()> {
        self.drivers.poll(cx, work_budget);
        Ok(())
    }

    /// The reactor whose timers wake this table's waiters.
    #[cfg(test)]
    pub(super) fn timers(&self) -> &Rc<crate::runtime::Reactor> {
        &self.timers
    }

    fn notify_drain(&self) {
        let wake = self.drain.borrow_mut().take();
        if let Some(wake) = wake {
            wake.wake();
        }
    }

    /// Stop new joins, tell every driver to stop, and wait until they finished. Expiring the
    /// shutdown scope cannot free live owners.
    pub fn drain<'a>(&'a self, scope: &'a RequestScope) -> crate::error::Operation<'a, ()> {
        // Initiate shutdown synchronously: dropping the returned future cannot
        // reopen admission or discard accepted work.
        self.stopping.set(true);
        let wakes: Vec<Waker> = self
            .entries
            .borrow_mut()
            .values_mut()
            .filter_map(|entry| entry.driver_waker.take())
            .collect();
        for wake in wakes {
            wake.wake();
        }
        self.waiting
            .wake_if(self.admission.policy().limits().queue_entries.get(), |_| {
                true
            });
        Box::pin(async move {
            let cancellation = scope.cancellation.subscribe()?;
            poll_fn(move |cx| {
                cancellation.register(cx.waker());
                self.poll_with_context(cx, 1024)?;
                if self.entries.borrow().is_empty()
                    && self.waiting.is_empty()
                    && self.drivers.pending() == 0
                {
                    return Poll::Ready(Ok(()));
                }
                scope.check()?;
                let previous = self.drain.borrow_mut().replace(cx.waker().clone());
                drop(previous);
                Poll::Pending
            })
            .await
        })
    }
}

pub(super) fn validate_context(page: &PageId, context: &OriginContext) -> Result<()> {
    if page.version.object != context.object {
        return Err(Error::InvalidRequest);
    }
    Ok(())
}

#[cfg(test)]
mod admission_wake_tests {
    use super::*;

    /// Serial completion, error, abandonment, and old cells cannot invent an outcome.
    #[test]
    fn expiry_snapshot_call_guards_and_generation_cells() {
        let clock = racer_io::SimClock::new(920);
        let sim_env = clock.ctx(0);
        let sim_ctx = sim_env.clone();
        let make = || {
            DriverDiagnostic(
                Rc::new(std::cell::Cell::new(DriverObservation {
                    stage: DriverStage::Starting,
                    since: sim_ctx.clock.now(),
                    cancel_seen: None,
                    abandoned: false,
                })),
                sim_ctx.clock.clone(),
            )
        };
        let old = make();
        for success in [false, true] {
            let result: Result<()> = {
                let _guard = old.call(DriverStage::DecryptCall);
                if success { Ok(()) } else { Err(Error::Io) }
            };
            assert_eq!(result.is_ok(), success);
            assert_eq!(old.0.get().stage, DriverStage::BetweenCalls);
        }
        let lifetime = DriverDiagnostic::lifetime(Some(old.clone()));
        let call = old.call(DriverStage::DiskReadCall);
        old.cancellation_seen();
        let first = old.0.get().cancel_seen;
        clock.advance(std::time::Duration::from_millis(2));
        old.cancellation_seen();
        assert_eq!(old.0.get().cancel_seen, first);
        drop(call);
        drop(lifetime);
        assert!(old.0.get().abandoned);
        assert_eq!(old.0.get().stage, DriverStage::BetweenCalls);
        let replacement = make();
        old.set(DriverStage::WorkReturned);
        assert_eq!(replacement.0.get().stage, DriverStage::Starting);
        let lifetime = DriverDiagnostic::lifetime(Some(replacement.clone()));
        let call = replacement.call(DriverStage::PublishCall);
        replacement.set(DriverStage::WorkReturned);
        drop(call);
        drop(lifetime);
        assert_eq!(replacement.0.get().stage, DriverStage::WorkReturned);
        assert!(!replacement.0.get().abandoned);
    }

    /// A successor can install its notification synchronously during ticket removal.
    #[test]
    fn bounded_admission_reentrant_successor_registration_survives_head_drop() {
        let env = racer_io::Env::host();
        thread_local! {
            static CALLBACK: RefCell<Option<Box<dyn FnOnce()>>> = RefCell::new(None);
        }
        struct Reenter;
        impl std::task::Wake for Reenter {
            fn wake(self: std::sync::Arc<Self>) {
                self.wake_by_ref();
            }
            fn wake_by_ref(self: &std::sync::Arc<Self>) {
                let callback = CALLBACK.with(|slot| slot.borrow_mut().take());
                if let Some(callback) = callback {
                    callback();
                }
            }
        }
        let admission = Rc::new(flow_control::Quotas::new(AdmissionPolicy::new(
            crate::test_support::cluster::config(false).limits,
        )));
        let flights = Rc::new(Flights::new(
            admission.clone(),
            crate::test_support::availability(&env),
            racer_io::Clock::host(),
            std::rc::Rc::new(crate::drivers::DriverQueue::new(1024)),
            crate::test_support::timers(&env),
        ));
        let page = crate::memory::tests::bundle_for(
            &admission,
            crate::model::VersionMetadata {
                version: crate::model::ObjectVersion {
                    object: crate::model::ObjectId {
                        cache: racer_wire::control::CacheId(
                            crate::test_support::security::CACHE.into(),
                        ),
                        key: crate::model::CacheKey([0; 32]),
                    },
                    etag: crate::model::StrongEtag::test_value("wake"),
                },
                length: 3,
                content_type: None,
            },
        )
        .plaintext
        .page()
        .clone();
        let head = flights
            .waiting
            .enter(
                page.clone(),
                flights.clock().now(),
                &Context::from_waker(Waker::noop()),
            )
            .unwrap();
        let head_id = head.sequence();
        let reentrant = Waker::from(std::sync::Arc::new(Reenter));
        let tail = flights
            .waiting
            .enter(
                page,
                flights.clock().now(),
                &Context::from_waker(&reentrant),
            )
            .unwrap();
        let tail_id = tail.sequence();
        let count = std::sync::Arc::new(crate::test_support::WakeCounter::default());
        let next_wake = Waker::from(count.clone());
        *flights.capacity_wake.borrow_mut() = Some((head_id, Waker::noop().clone()));
        let owner = flights.clone();
        CALLBACK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                assert_eq!(owner.waiting.len(), 1);
                assert!(owner.capacity_wake.borrow().is_none());
                *owner.capacity_wake.borrow_mut() = Some((tail_id, next_wake));
            }))
        });
        let charge =
            flights.flight_charge(admission.reserve(None, ResourceClass::Flight, 1).unwrap());
        drop(AdmissionTicket {
            ticket: Some(head),
            wake: flights.capacity_wake.clone(),
            flights: &flights,
        });
        assert_eq!(flights.capacity_wake.borrow().as_ref().unwrap().0, tail_id);
        drop(charge);
        assert_eq!(count.count(), 1);
        drop(AdmissionTicket {
            ticket: Some(tail),
            wake: flights.capacity_wake.clone(),
            flights: &flights,
        });
        assert_eq!(flights.admission_state(), (0, 0, false));
    }
}
