//! Bounded owned offload, with admission reserved through completion consumption.
//!
//! The caller owns execution, payloads, scope policy and result classification.
//! Dropping a waiter abandons delivery, not the accepted job or its credit.

use crate::Scope;
use crate::xthread::spsc::{self as channel, Receiver, Sender};
use futures::task::AtomicWaker;
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, VecDeque, btree_map::Entry},
    num::NonZeroUsize,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Context, Poll, Waker},
};

/// Worker-local client state. Accepted operations wait for completion, not cancellation.
pub struct Client<I: Identity, C, S: Scope> {
    waiters: Waiters<I, C>,

    pending: AdmissionQueue<S>,

    drain_waiter: RefCell<Option<(S, Waker)>>,
}

impl<I: Identity + 'static, C: Reserved<I> + 'static, S: Scope> Client<I, C, S>
where
    S::Error: From<Error>,
{
    /// Allocate bounded admission waiters independently of application payloads.
    pub fn new(capacity: NonZeroUsize) -> Self {
        Self {
            waiters: Waiters::default(),
            pending: AdmissionQueue::new(capacity),
            drain_waiter: RefCell::new(None),
        }
    }

    /// Reserve, publish, and await the exact completion while retaining accepted owners.
    pub async fn execute<J: Reserved<I>>(
        &self,
        port: &ClientPort<I, J, C>,
        scope: &S,
        now: std::time::Instant,
        identify: impl FnOnce(u64) -> I,
        build: impl FnOnce(Permit<I>) -> J,
        submitted: impl FnOnce(&mut J),
    ) -> crate::Result<C, S::Error> {
        self.execute_with(port, scope, now, identify, build, |job| {
            port.try_submit(job, submitted)
        })
        .await
    }

    /// Keep the same admission and delivery fences while the owner chooses when
    /// to notify its worker. Dispatch must publish through the supplied port.
    pub async fn execute_with<J: Reserved<I>>(
        &self,
        port: &ClientPort<I, J, C>,
        scope: &S,
        now: std::time::Instant,
        identify: impl FnOnce(u64) -> I,
        build: impl FnOnce(Permit<I>) -> J,
        dispatch: impl FnOnce(J) -> Result<(), SendFailure<J>>,
    ) -> crate::Result<C, S::Error> {
        scope.check()?;
        let cancellation = scope.cancel_wait();
        let capacity_waiter =
            std::future::poll_fn(|cx| Poll::Ready(self.pending.enter(scope.clone(), now, cx)))
                .await?;
        let id = identify(capacity_waiter.sequence());
        let permit = std::future::poll_fn(|cx| {
            if let Some(cancellation) = &cancellation {
                cancellation.register(cx.waker());
            }
            scope.check()?;
            capacity_waiter.poll(cx, |cx| port.poll_reserve(cx, id).map_err(S::Error::from))
        })
        .await?;
        drop(capacity_waiter);
        let job = build(permit);
        let registration =
            std::future::poll_fn(|cx| Poll::Ready(self.waiters.register_guard(id, cx.waker())))
                .await;
        if let Err(failure) = dispatch(job) {
            self.waiters.remove(id);
            return Err(failure.error.into());
        }
        let result = std::future::poll_fn(|cx| match self.waiters.poll_result(id, cx) {
            Poll::Ready(Err(error)) => Poll::Ready(Err(error.into())),
            Poll::Ready(Ok(completion)) => {
                scope.check()?;
                Poll::Ready(Ok(completion))
            }
            Poll::Pending if port.completions_closed() && port.outstanding() == 0 => {
                Poll::Ready(Err(crate::Error::Unavailable.into()))
            }
            Poll::Pending => Poll::Pending,
        })
        .await;
        drop(registration);
        result
    }

    /// Reap independently of delivery futures; observation remains application policy.
    pub fn poll_budgeted<J: Reserved<I>>(
        &self,
        port: &ClientPort<I, J, C>,
        budget: usize,
        mut observe: impl FnMut(&C),
    ) -> crate::Result<(), S::Error> {
        let mut delivered = 0;
        while delivered < budget {
            let Some(completion) = port.receive()? else {
                break;
            };
            observe(&completion);
            let id = completion.permit().id();
            self.waiters.deliver(id, completion);
            delivered += 1;
        }
        if budget != 0 && delivered == budget {
            // The producer's wake for completions still queued may already
            // have been consumed, so ask the driver for another turn rather
            // than letting it park on them.
            port.handoff.client_waker.wake();
        }
        if port.completions_closed() {
            port.discard_closed();
            self.waiters.worker_closed(budget, port.outstanding() == 0);
        }
        self.pending.wake_if(budget, |scope| {
            scope.check().is_err() || port.submissions_closed()
        });
        let wake = self
            .drain_waiter
            .borrow()
            .as_ref()
            .filter(|(scope, _)| scope.check().is_err())
            .map(|(_, waker)| waker.clone());
        if let Some(waker) = wake {
            waker.wake();
        }
        Ok(())
    }

    /// Cancel delivery on scope expiry but fence all accepted work before returning.
    pub async fn drain<J: Reserved<I>>(
        &self,
        port: &ClientPort<I, J, C>,
        scope: &S,
        mut observe: impl FnMut(&C),
    ) -> crate::Result<(), S::Error> {
        let cancellation = scope.cancel_wait();
        /// Clear stale driver wake registrations even when the drain future is dropped.
        struct Guard<'a, S>(&'a RefCell<Option<(S, Waker)>>);
        impl<S> Drop for Guard<'_, S> {
            /// Detach the drain wake without changing accepted ownership.
            fn drop(&mut self) {
                self.0.borrow_mut().take();
            }
        }
        let _guard = Guard(&self.drain_waiter);
        std::future::poll_fn(|cx| {
            if scope.check().is_ok()
                && let Some(cancellation) = &cancellation
            {
                cancellation.register(cx.waker());
            }
            *self.drain_waiter.borrow_mut() = Some((scope.clone(), cx.waker().clone()));
            port.register_driver(cx.waker());
            port.register_capacity(cx.waker());
            self.poll_budgeted(port, port.capacity(), &mut observe)?;
            if scope.check().is_err() {
                self.waiters.abandon_all();
            }
            if port.outstanding() == 0 {
                Poll::Ready(Ok(()))
            } else {
                Poll::Pending
            }
        })
        .await
    }

    /// Whether all delivery registrations have been consumed or detached.
    pub fn is_empty(&self) -> bool {
        self.waiters.is_empty()
    }

    /// Inspect bounded admission and delivery registrations in integration tests.
    pub fn waiter_counts(&self) -> (usize, usize) {
        (self.pending.len(), self.waiters.len())
    }
}

/// Bounded synchronous worker loop retaining rejected completion publication.
pub struct Worker<C> {
    pending: Option<C>,

    closed: bool,
}

impl<C> Default for Worker<C> {
    /// Start without a pending completion or an observed end of stream.
    fn default() -> Self {
        Self {
            pending: None,
            closed: false,
        }
    }
}

impl<C> Worker<C> {
    /// Publish the previous completion before processing another job, including the last turn.
    pub fn poll<I: Identity, J: Reserved<I>>(
        &mut self,
        port: &mut WorkerPort<I, J, C>,
        cx: &mut Context<'_>,
        budget: usize,
        mut process: impl FnMut(J) -> C,
    ) -> Result<(), Error>
    where
        C: Reserved<I>,
    {
        let mut exhausted = budget != 0;
        for _ in 0..budget {
            if let Some(completion) = self.pending.take()
                && let Err(failure) = port.complete(completion)
            {
                self.pending = Some(failure.command);
                return Err(failure.error);
            }
            match port.poll_job(cx) {
                Poll::Pending => {
                    exhausted = false;
                    break;
                }
                Poll::Ready(Err(error)) => return Err(error.into()),
                Poll::Ready(Ok(None)) => {
                    self.closed = true;
                    exhausted = false;
                    break;
                }
                Poll::Ready(Ok(Some(job))) => self.pending = Some(process(job)),
            }
        }
        if let Some(completion) = self.pending.take()
            && let Err(failure) = port.complete(completion)
        {
            self.pending = Some(failure.command);
            return Err(failure.error);
        }
        if exhausted {
            cx.waker().wake_by_ref();
        }
        Ok(())
    }

    /// Closure is a fence only once no unpublished completion remains.
    pub fn is_drained(&self) -> bool {
        self.closed && self.pending.is_none()
    }
}

/// Caller-defined ticket identity. Sequences must increase within a generation.
pub trait Identity: Copy + Ord {
    /// Application owner that may submit work to this pair.
    type Owner: Eq;

    /// Return the application owner associated with this ticket.
    fn owner(self) -> Self::Owner;

    /// Return the pair generation, changed when its sequence space is replaced.
    fn generation(self) -> u64;

    /// Return the monotonically increasing ticket sequence.
    fn sequence(self) -> u64;
}

/// Admission or delivery failure without relinquishing a caller-owned payload.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// The owner, generation, sequence, or pair does not match.
    Stale,
    /// The runtime rejected work because of capacity or availability.
    Runtime(crate::Error),
}

impl From<crate::Error> for Error {
    /// Preserve the runtime failure as an offload admission or delivery error.
    fn from(error: crate::Error) -> Self {
        Self::Runtime(error)
    }
}

/// Rejected publication with the original payload still owned by the caller.
pub struct SendFailure<T> {
    /// The payload whose ownership was not transferred.
    pub command: T,

    /// Why publication failed.
    pub error: Error,
}

impl<T> From<channel::SendFailure<T>> for SendFailure<T> {
    /// Translate the error without dropping or replacing the rejected payload.
    fn from(failure: channel::SendFailure<T>) -> Self {
        Self {
            command: failure.command,
            error: failure.error.into(),
        }
    }
}

/// Non-cloneable reservation of submission AND completion space.
/// Keep this after payload fields so their destructors run before credit release.
pub struct Permit<I> {
    handoff: Arc<Handoff<I>>,

    id: I,
}

impl<I: Copy> Permit<I> {
    /// Return the accepted ticket identity without transferring its reservation.
    pub fn id(&self) -> I {
        self.id
    }
}

impl<I> Drop for Permit<I> {
    /// Release one admission credit and notify the sole capacity waiter.
    fn drop(&mut self) {
        self.handoff.outstanding.fetch_sub(1, Ordering::AcqRel);
        self.handoff.capacity_waker.wake();
    }
}

/// Jobs and completions retain their permit until execution and consumption fence
/// their payloads. A completion must inherit the accepted job's exact permit.
pub trait Reserved<I> {
    /// Borrow the exact permit retained by this job or completion.
    fn permit(&self) -> &Permit<I>;
}

/// Unique producer/consumer endpoints, movable to their respective threads.
pub struct ClientPort<I, J, C> {
    handoff: Arc<Handoff<I>>,

    jobs: Sender<J>,

    completions: Receiver<C>,

    last_sequence: Cell<Option<u64>>,
}

/// Unique worker endpoint that receives jobs and publishes their completions.
pub struct WorkerPort<I, J, C> {
    handoff: Arc<Handoff<I>>,

    jobs: Option<Receiver<J>>,

    completions: Sender<C>,
}

/// Paired client and worker endpoints sharing fixed admission capacity.
type PortPair<I, J, C> = (ClientPort<I, J, C>, WorkerPort<I, J, C>);

/// Allocate both fixed-capacity queues without starting a service. The sequence
/// in `identity` is ignored; the first reservation may use any sequence.
pub fn try_pair<I: Identity, J: Reserved<I>, C: Reserved<I>>(
    identity: I,
    capacity: NonZeroUsize,
) -> crate::Result<PortPair<I, J, C>> {
    let (jobs_tx, jobs_rx) = channel::bounded(capacity.get())?;
    let (results_tx, results_rx) = channel::bounded(capacity.get())?;
    let handoff = Arc::new(Handoff {
        identity,
        capacity,
        outstanding: AtomicUsize::new(0),
        closed: AtomicBool::new(false),
        capacity_waker: AtomicWaker::new(),
        worker_waker: AtomicWaker::new(),
        worker_poll_waker: AtomicWaker::new(),
        client_waker: AtomicWaker::new(),
    });
    Ok((
        ClientPort {
            handoff: handoff.clone(),
            jobs: jobs_tx,
            completions: results_rx,
            last_sequence: Cell::new(None),
        },
        WorkerPort {
            handoff,
            jobs: Some(jobs_rx),
            completions: results_tx,
        },
    ))
}

impl<I: Identity, J: Reserved<I>, C: Reserved<I>> ClientPort<I, J, C> {
    /// Return the pair identity; its initial sequence is not a reservation.
    pub fn identity(&self) -> I {
        self.handoff.identity
    }

    /// Return the joint limit on jobs and unconsumed completions.
    pub fn capacity(&self) -> usize {
        self.handoff.capacity.get()
    }

    /// Count permits still retained by callers, accepted jobs, or completions.
    pub fn outstanding(&self) -> usize {
        self.handoff.outstanding.load(Ordering::Acquire)
    }

    /// Whether reservations and submissions have permanently closed.
    pub fn submissions_closed(&self) -> bool {
        self.handoff.closed.load(Ordering::Acquire)
    }

    /// Whether the worker closed completion publication, not an ownership fence.
    pub fn completions_closed(&self) -> bool {
        self.completions.is_closed()
    }

    /// Replace the local driver's completion and worker-loss notification waker.
    pub fn register_driver(&self, waker: &Waker) {
        self.handoff.client_waker.register(waker);
    }

    /// Replace the sole capacity waiter's notification waker before checking it.
    pub fn register_capacity(&self, waker: &Waker) {
        self.handoff.capacity_waker.register(waker);
    }

    /// Register before checking capacity. Pending does not consume the sequence.
    pub fn poll_reserve(&self, cx: &mut Context<'_>, id: I) -> Poll<Result<Permit<I>, Error>> {
        self.register_capacity(cx.waker());
        if self.submissions_closed() {
            return Poll::Ready(Err(crate::Error::Unavailable.into()));
        }
        if id.owner() != self.handoff.identity.owner()
            || id.generation() != self.handoff.identity.generation()
            || self
                .last_sequence
                .get()
                .is_some_and(|last| id.sequence() <= last)
        {
            return Poll::Ready(Err(Error::Stale));
        }
        if self
            .handoff
            .outstanding
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < self.capacity()).then_some(n + 1)
            })
            .is_err()
        {
            return Poll::Pending;
        }
        self.last_sequence.set(Some(id.sequence()));
        Poll::Ready(Ok(Permit {
            handoff: self.handoff.clone(),
            id,
        }))
    }

    /// The hook runs only after pair/close validation, immediately before the
    /// publication attempt, so caller timing excludes reservation waits.
    pub fn try_submit(
        &self,
        job: J,
        before_publish: impl FnOnce(&mut J),
    ) -> Result<(), SendFailure<J>> {
        self.try_submit_deferred(job, before_publish)?;
        self.notify_worker();
        Ok(())
    }

    /// Publish accepted work without notifying the driver yet. The owner MUST
    /// notify before ending its turn, including error and unwind paths. Use
    /// `poll_job_notified` on the worker to avoid an independent channel wake.
    /// Capacity and validation are unchanged.
    pub fn try_submit_deferred(
        &self,
        mut job: J,
        before_publish: impl FnOnce(&mut J),
    ) -> Result<(), SendFailure<J>> {
        if !Arc::ptr_eq(&self.handoff, &job.permit().handoff) || self.submissions_closed() {
            return Err(SendFailure {
                command: job,
                error: crate::Error::Unavailable.into(),
            });
        }
        before_publish(&mut job);
        self.jobs.try_send(job)?;
        Ok(())
    }

    /// Notify the worker after one or more deferred publications.
    pub fn notify_worker(&self) {
        self.handoff.worker_waker.wake();
        self.handoff.worker_poll_waker.wake();
    }

    /// Poll the sole completion waiter; `None` means publication closed and drained.
    pub fn poll_completion(&self, cx: &mut Context<'_>) -> Poll<crate::Result<Option<C>>> {
        self.completions.poll_receive_shared(cx)
    }

    /// Take one completion without waiting; `None` may mean temporarily empty.
    pub fn receive(&self) -> crate::Result<Option<C>> {
        self.completions.receive_shared()
    }

    /// Discard orphaned jobs only after the unique worker receiver is destroyed.
    pub fn discard_closed(&self) {
        if self.completions_closed() {
            self.jobs.discard_closed();
        }
    }
}

impl<I, J, C> ClientPort<I, J, C> {
    /// Permanently reject new work while leaving accepted completions readable.
    pub fn close_submissions(&self) {
        self.handoff.closed.store(true, Ordering::Release);
        self.jobs.close();
        self.handoff.worker_waker.wake();
        self.handoff.worker_poll_waker.wake();
        self.handoff.capacity_waker.wake();
    }
}

impl<I, J, C> Drop for ClientPort<I, J, C> {
    /// Close admission and notify both the worker driver and capacity waiter.
    fn drop(&mut self) {
        self.close_submissions();
    }
}

impl<I: Identity, J: Reserved<I>, C: Reserved<I>> WorkerPort<I, J, C> {
    /// Replace the worker driver's submission and closure notification waker.
    pub fn register_driver(&self, waker: &Waker) {
        self.handoff.worker_waker.register(waker);
    }

    /// Replace the batched publication/closure polling waker. A share of
    /// helpers registers one dispatcher here instead of one waker per helper.
    pub fn register_notification(&self, waker: &Waker) {
        self.handoff.worker_poll_waker.register(waker);
    }

    /// Whether the producer closed publication; accepted jobs may remain.
    pub fn jobs_closed(&self) -> bool {
        self.jobs.as_ref().is_none_or(|jobs| jobs.is_closed())
    }

    /// None means closed and all accepted jobs consumed, not temporarily empty.
    pub fn poll_job(&mut self, cx: &mut Context<'_>) -> Poll<crate::Result<Option<J>>> {
        self.jobs
            .as_mut()
            .expect("live worker endpoint")
            .poll_receive(cx)
    }

    /// Poll using batched driver notifications, with a separate polling waiter
    /// that cannot replace the registered runtime driver. Do not mix this with
    /// an outstanding `poll_job` channel waiter.
    pub fn poll_job_notified(&mut self, cx: &mut Context<'_>) -> Poll<crate::Result<Option<J>>> {
        // One wake path for both jobs and closure. In particular, do not also
        // register the SPSC readable waker: deferred publication must be able
        // to batch driver notifications without waking a second registration.
        // Keep the worker-level driver independent of an operation poll. A
        // diagnostic/noop polling context must never replace that driver.
        self.handoff.worker_poll_waker.register(cx.waker());
        let jobs = self.jobs.as_mut().expect("live worker endpoint");
        match jobs.receive() {
            Ok(None) if !jobs.is_closed() => Poll::Pending,
            // Acquiring close also acquires the final publication.
            Ok(None) => Poll::Ready(jobs.receive()),
            result => Poll::Ready(result),
        }
    }

    /// Take one job without registering a waker; `None` means currently empty or closed.
    /// For a cooperating helper that runs this endpoint's jobs on its owner's behalf.
    pub fn try_job(&mut self) -> crate::Result<Option<J>> {
        match self.jobs.as_mut() {
            Some(jobs) => jobs.receive(),
            None => Ok(None),
        }
    }

    /// Whether at least one accepted job is waiting; may be stale at once.
    pub fn has_jobs(&self) -> bool {
        self.jobs.as_ref().is_some_and(|jobs| !jobs.is_empty())
    }

    /// Publish a completion retaining its original permit, or return it unchanged.
    pub fn complete(&mut self, completion: C) -> Result<(), SendFailure<C>> {
        if !Arc::ptr_eq(&self.handoff, &completion.permit().handoff) {
            return Err(SendFailure {
                command: completion,
                error: Error::Stale,
            });
        }
        self.completions.try_send(completion)?;
        self.handoff.client_waker.wake();
        Ok(())
    }
}

impl<I, J, C> Drop for WorkerPort<I, J, C> {
    /// Close admission and reclaim queued jobs before announcing completion EOF.
    fn drop(&mut self) {
        self.handoff.closed.store(true, Ordering::Release);
        // Destroy queued payloads before announcing completion EOF.
        if let Some(mut jobs) = self.jobs.take() {
            while let Ok(Some(job)) = jobs.receive() {
                drop(job);
            }
        }
        self.completions.close();
        self.handoff.client_waker.wake();
        self.handoff.capacity_waker.wake();
    }
}

/// Worker-local bounded FIFO before ownership is accepted by an offload port.
/// A separate bound on pending admissions prevents unbounded parked futures.
/// Scopes are opaque: callers decide which ones need cancellation/expiry wakes.
pub struct AdmissionQueue<S> {
    capacity: NonZeroUsize,

    sequence: Cell<u64>,

    pending: RefCell<VecDeque<Pending<S>>>,

    cursor: Cell<usize>,
}

/// Scalar queue facts captured without touching scopes or wake callbacks.
#[derive(Clone, Copy, Debug)]
pub struct AdmissionSnapshot {
    pub queued: usize,

    pub capacity: usize,

    pub head: Option<u64>,

    pub head_age_us: Option<u64>,

    pub tail_age_us: Option<u64>,
}

impl<S> AdmissionQueue<S> {
    /// Inspect only the FIFO endpoints, without scanning or invoking callbacks.
    pub fn snapshot(&self, now: std::time::Instant) -> AdmissionSnapshot {
        let pending = self.pending.borrow();
        let age = |entry: &Pending<S>| {
            u64::try_from(now.saturating_duration_since(entry.entered).as_micros())
                .unwrap_or(u64::MAX)
        };
        AdmissionSnapshot {
            queued: pending.len(),
            capacity: self.capacity.get(),
            head: pending.front().map(|entry| entry.sequence),
            head_age_us: pending.front().map(age),
            tail_age_us: pending.back().map(age),
        }
    }

    /// Bound the number of waiting futures independently of accepted work.
    pub fn new(capacity: NonZeroUsize) -> Self {
        Self {
            capacity,
            sequence: Cell::new(0),
            pending: RefCell::new(VecDeque::new()),
            cursor: Cell::new(0),
        }
    }

    /// Count futures waiting for admission, excluding accepted work.
    pub fn len(&self) -> usize {
        self.pending.borrow().len()
    }

    /// Whether no futures are waiting for admission.
    pub fn is_empty(&self) -> bool {
        self.pending.borrow().is_empty()
    }

    /// Admission consumes a sequence even if the guard is subsequently dropped.
    /// Saturation consumes neither a queue slot nor a sequence. Overflow requires
    /// draining and a new pair generation, never sequence reuse.
    /// `now` stamps the admission in the caller's clock domain.
    pub fn enter(
        &self,
        scope: S,
        now: std::time::Instant,
        cx: &Context<'_>,
    ) -> crate::Result<CapacityWaiter<'_, S>> {
        // RawWaker clone/drop are caller code, just like wake. Snapshot before
        // borrowing, then validate capacity/sequence after any reentrant clone.
        let waker = Rc::new(cx.waker().clone());
        let scope = Rc::new(scope);
        let entered = now;
        let mut pending = self.pending.borrow_mut();
        if pending.len() >= self.capacity.get() {
            return Err(crate::Error::Overloaded);
        }
        let sequence = self
            .sequence
            .get()
            .checked_add(1)
            .ok_or(crate::Error::Unavailable)?;
        self.sequence.set(sequence);
        pending.push_back(Pending {
            sequence,
            entered,
            waker,
            scope,
        });
        Ok(CapacityWaiter {
            queue: self,
            sequence,
            entered,
        })
    }

    /// Snapshot at most budget entries, rotating across turns. Predicates and all
    /// waker callbacks run outside the borrow and may reenter this queue.
    pub fn wake_if(&self, budget: usize, mut predicate: impl FnMut(&S) -> bool) {
        let candidates = {
            let pending = self.pending.borrow();
            let mut wakes = Vec::new();
            for _ in 0..budget.min(pending.len()) {
                let index = self.cursor.get() % pending.len();
                self.cursor.set(index + 1);
                let entry = &pending[index];
                wakes.push((entry.scope.clone(), entry.waker.clone()));
            }
            wakes
        };
        for (scope, wake) in candidates {
            if predicate(&scope) {
                wake.wake_by_ref();
            }
        }
    }
}

/// Drop removes only pre-admission waiting state, never an accepted job/permit.
/// Drop this guard after successful reservation, before publishing the job.
pub struct CapacityWaiter<'a, S> {
    queue: &'a AdmissionQueue<S>,

    sequence: u64,

    entered: std::time::Instant,
}

impl<S> CapacityWaiter<'_, S> {
    /// Return the fixed admission timestamp, not the latest poll time.
    pub fn entered(&self) -> std::time::Instant {
        self.entered
    }

    /// Return this admission attempt's unique sequence, never reused on drop.
    pub fn sequence(&self) -> u64 {
        self.sequence
    }

    /// Only the head may register for port capacity; later waiters cannot steal
    /// its wake or overtake it. Check caller cancellation before invoking this.
    pub fn poll<T>(
        &self,
        cx: &mut Context<'_>,
        reserve: impl FnOnce(&mut Context<'_>) -> Poll<T>,
    ) -> Poll<T> {
        let waker = Rc::new(cx.waker().clone());
        let mut pending = self.queue.pending.borrow_mut();
        let entry = pending
            .iter_mut()
            .find(|entry| entry.sequence == self.sequence)
            .expect("live capacity waiter");
        let old = std::mem::replace(&mut entry.waker, waker);
        let head = pending
            .front()
            .is_none_or(|entry| entry.sequence == self.sequence);
        drop(pending);
        drop(old);
        if !head {
            return Poll::Pending;
        }
        reserve(cx)
    }
}

impl<S> Drop for CapacityWaiter<'_, S> {
    /// Remove this FIFO entry and wake its successor outside the queue borrow.
    fn drop(&mut self) {
        let (removed, wake) = {
            let mut pending = self.queue.pending.borrow_mut();
            let removed = pending
                .iter()
                .position(|entry| entry.sequence == self.sequence)
                .and_then(|index| pending.remove(index));
            (removed, pending.front().map(|entry| entry.waker.clone()))
        };
        drop(removed);
        if let Some(wake) = wake {
            wake.wake_by_ref();
        }
    }
}

#[cfg(test)]
mod expiry_snapshot_tests {
    use super::*;

    /// Reading endpoint ages leaves tickets and wake ownership unchanged.
    #[test]
    fn expiry_snapshot_queue_endpoint_ages() {
        let clock = crate::SimClock::new(918);
        let queue = AdmissionQueue::new(NonZeroUsize::new(3).unwrap());
        let cx = Context::from_waker(Waker::noop());
        let head = queue.enter((), clock.now(), &cx).unwrap();
        clock.advance(std::time::Duration::from_millis(30));
        let tail = queue.enter((), clock.now(), &cx).unwrap();
        clock.advance(std::time::Duration::from_millis(20));
        let snapshot = queue.snapshot(clock.now());
        assert_eq!(snapshot.queued, 2);
        assert_eq!(snapshot.head, Some(head.sequence()));
        assert_eq!(snapshot.head_age_us, Some(50_000));
        assert_eq!(snapshot.tail_age_us, Some(20_000));
        assert_ne!(snapshot.head, Some(tail.sequence()));
        drop(head);
        assert_eq!(queue.snapshot(clock.now()).head, Some(tail.sequence()));
        drop(tail);
        let snapshot = queue.snapshot(clock.now());
        assert_eq!(snapshot.queued, 0);
        assert_eq!(snapshot.head_age_us, None);
        assert_eq!(snapshot.tail_age_us, None);
    }
}

/// Worker-local delivery registry. Callers register only after admission; the
/// retained completion's permit continues charging capacity until consumption.
pub struct Waiters<I, C> {
    entries: RefCell<BTreeMap<I, Waiter<C>>>,

    cursor: Cell<Option<I>>,

    generation: Cell<u64>,
}

/// Dropping the waiting future abandons delivery; accepted owners stay fenced by
/// their permits until completion reap or worker loss, independently of this guard.
pub struct Registration<'a, I: Copy + Ord, C> {
    waiters: &'a Waiters<I, C>,

    id: I,

    generation: u64,
}

impl<I: Copy + Ord, C> Drop for Registration<'_, I, C> {
    /// Abandon only the registered generation, leaving any replacement untouched.
    fn drop(&mut self) {
        self.waiters
            .abandon_generation(self.id, Some(self.generation));
    }
}

impl<I: Copy + Ord, C> Default for Waiters<I, C> {
    /// Initialize an empty local registry with an unused generation sequence.
    fn default() -> Self {
        Self {
            entries: RefCell::new(BTreeMap::new()),
            cursor: Cell::new(None),
            generation: Cell::new(0),
        }
    }
}

impl<I: Copy + Ord, C> Waiters<I, C> {
    /// Count registered accepted jobs, including abandoned but unfenced jobs.
    pub fn len(&self) -> usize {
        self.entries.borrow().len()
    }

    /// Whether there are no retained delivery registrations.
    pub fn is_empty(&self) -> bool {
        self.entries.borrow().is_empty()
    }

    /// Insert a unique accepted identity and return its exact registration generation.
    /// Duplicate live registrations are rejected, never replaced; exhausted
    /// generations fail before inserting any entry.
    fn try_register(&self, id: I, waker: &Waker) -> crate::Result<u64> {
        let waker = Rc::new(waker.clone());
        let mut entries = self.entries.borrow_mut();
        let Entry::Vacant(entry) = entries.entry(id) else {
            return Err(crate::Error::AlreadyExists);
        };
        let generation = self
            .generation
            .get()
            .checked_add(1)
            .ok_or(crate::Error::Unavailable)?;
        self.generation.set(generation);
        entry.insert(Waiter {
            generation,
            waker,
            abandoned: false,
            result: None,
        });
        Ok(generation)
    }

    /// Register a unique identity, treating reuse as caller misuse.
    #[cfg(test)]
    fn register(&self, id: I, waker: &Waker) {
        self.try_register(id, waker)
            .expect("unique waiter registration");
    }

    /// Register accepted work and return a guard that abandons only this generation.
    /// Panics on a duplicate live identity or exhausted registration generations.
    pub fn register_guard(&self, id: I, waker: &Waker) -> Registration<'_, I, C> {
        let generation = self
            .try_register(id, waker)
            .expect("unique waiter registration");
        Registration {
            waiters: self,
            id,
            generation,
        }
    }

    /// Remove a registration after rejected submission, before any acceptance.
    pub fn remove(&self, id: I) {
        let removed = self.entries.borrow_mut().remove(&id);
        drop(removed);
    }

    /// Abandon an identity directly when no generation guard is involved.
    #[cfg(test)]
    fn abandon(&self, id: I) {
        self.abandon_generation(id, None);
    }

    /// Stop delivery only for the matching generation, retaining unfenced owners.
    fn abandon_generation(&self, id: I, generation: Option<u64>) {
        let mut entries = self.entries.borrow_mut();
        let mut removed = None;
        if let Some(waiter) = entries.get_mut(&id) {
            if generation.is_some_and(|generation| generation != waiter.generation) {
                return;
            }
            if waiter.result.is_some() {
                removed = entries.remove(&id);
            } else {
                waiter.abandoned = true;
            }
        }
        drop(entries);
        drop(removed);
    }

    /// A missing registration or abandoned completed result is canceled. Scope
    /// checks belong after Ready: cancellation cannot bypass the completion fence.
    pub fn poll_result(&self, id: I, cx: &mut Context<'_>) -> Poll<crate::Result<C>> {
        let waker = Rc::new(cx.waker().clone());
        let mut entries = self.entries.borrow_mut();
        let Some(waiter) = entries.get_mut(&id) else {
            return Poll::Ready(Err(crate::Error::Canceled));
        };
        let old = std::mem::replace(&mut waiter.waker, waker);
        if let Some(result) = waiter.result.take() {
            let abandoned = waiter.abandoned;
            let removed = entries.remove(&id);
            drop(entries);
            drop((old, removed));
            if abandoned {
                Poll::Ready(Err(crate::Error::Canceled))
            } else {
                Poll::Ready(Ok(result))
            }
        } else {
            drop(entries);
            drop(old);
            Poll::Pending
        }
    }

    /// Unknown or abandoned completions are dropped, never delivered to a new ID.
    pub fn deliver(&self, id: I, completion: C) {
        let mut completion = Some(completion);
        let mut removed = None;
        let wake = {
            let mut entries = self.entries.borrow_mut();
            if let Some(waiter) = entries.get_mut(&id) {
                if waiter.abandoned {
                    removed = entries.remove(&id);
                    None
                } else if waiter.result.is_some() {
                    // First completion wins. Never overwrite an unread owner.
                    None
                } else {
                    let wake = waiter.waker.clone();
                    waiter.result = completion.take();
                    Some(wake)
                }
            } else {
                None
            }
        };
        let wake = wake.or_else(|| removed.as_ref().map(|waiter| waiter.waker.clone()));
        drop((removed, completion));
        if let Some(wake) = wake {
            wake.wake_by_ref();
        }
    }

    /// Only call with fenced=true after worker loss AND zero outstanding owners.
    /// Bounded round-robin wakes let live futures observe worker loss themselves.
    pub fn worker_closed(&self, budget: usize, fenced: bool) {
        use std::ops::Bound::{Excluded, Unbounded};
        let mut abandoned = Vec::new();
        let wakes: Vec<_> = {
            let entries = self.entries.borrow();
            let start = self.cursor.get().map_or(Unbounded, Excluded);
            let mut wakes = Vec::new();
            for (id, waiter) in entries
                .range((start, Unbounded))
                .chain(entries.iter())
                .take(budget.min(entries.len()))
            {
                self.cursor.set(Some(*id));
                if !waiter.abandoned {
                    wakes.push(waiter.waker.clone());
                } else if fenced {
                    abandoned.push(*id);
                    wakes.push(waiter.waker.clone());
                }
            }
            wakes
        };
        for id in abandoned {
            self.remove(id);
        }
        for wake in wakes {
            wake.wake_by_ref();
        }
    }

    /// Cancel delivery, releasing only completions already fenced by execution.
    pub fn abandon_all(&self) {
        // Extract in one ordered pass, but keep all payloads alive until the
        // borrow ends. Their destructors may reenter and mutate this registry.
        let removed: Vec<_> = self
            .entries
            .borrow_mut()
            .extract_if(.., |_, waiter| {
                waiter.abandoned = true;
                waiter.result.is_some()
            })
            .collect();
        let wakes: Vec<_> = removed
            .iter()
            .map(|(_, waiter)| waiter.waker.clone())
            .collect();
        drop(removed);
        for wake in wakes {
            wake.wake_by_ref();
        }
    }
}

/// Pair-wide accounting retained independently by both endpoints and every permit.
struct Handoff<I> {
    identity: I,

    capacity: NonZeroUsize,

    outstanding: AtomicUsize,

    closed: AtomicBool,

    capacity_waker: AtomicWaker,

    worker_waker: AtomicWaker,

    worker_poll_waker: AtomicWaker,

    client_waker: AtomicWaker,
}

/// A pre-admission waiter whose callbacks are snapshotted outside queue borrows.
struct Pending<S> {
    sequence: u64,

    entered: std::time::Instant,

    waker: Rc<Waker>,

    scope: Rc<S>,
}

/// Delivery state for one accepted identity, independent of its waiting future.
struct Waiter<C> {
    generation: u64,

    waker: Rc<Waker>,

    abandoned: bool,

    result: Option<C>,
}

/// Admission, delivery, reentry, and owner-lifetime state-space regressions.
#[cfg(test)]
mod tests {
    /// Deferred sends retain admission and wake once when the owner finishes a
    /// turn. Worker registration is checked before observing publication/close.
    #[test]
    fn deferred_notifications_preserve_capacity_job_and_close_wakes() {
        let (port, mut worker) = pair(7, 2);
        let drops = Arc::new(AtomicUsize::new(0));
        let (count, waker) = wake_counter();
        let (driver, driver_waker) = wake_counter();
        worker.register_driver(&driver_waker);
        let mut cx = Context::from_waker(&waker);
        assert!(worker.poll_job_notified(&mut cx).is_pending());
        for sequence in 1..=2 {
            assert!(
                port.try_submit_deferred(message(&port, sequence, &drops), |_| {})
                    .is_ok()
            );
        }
        assert_eq!(count.0.load(Ordering::SeqCst), 0);
        assert_eq!(driver.0.load(Ordering::SeqCst), 0);
        assert_eq!(port.outstanding(), 2);
        port.notify_worker();
        assert_eq!(count.0.load(Ordering::SeqCst), 1);
        assert_eq!(driver.0.load(Ordering::SeqCst), 1);
        let Poll::Ready(Ok(Some(first))) = worker.poll_job_notified(&mut cx) else {
            panic!("first job")
        };
        assert_eq!(first.permit().id().2, 1);
        let Poll::Ready(Ok(Some(second))) = worker.poll_job_notified(&mut cx) else {
            panic!("second job")
        };
        assert_eq!(second.permit().id().2, 2);
        assert!(worker.complete(first).is_ok());
        assert!(worker.complete(second).is_ok());
        drop(port.receive().unwrap());
        drop(port.receive().unwrap());
        assert_eq!(port.outstanding(), 0);
        assert_eq!(drops.load(Ordering::SeqCst), 2);
        assert!(worker.poll_job_notified(&mut cx).is_pending());
        worker.register_driver(&driver_waker);
        let before = count.0.load(Ordering::SeqCst);
        port.close_submissions();
        assert!(count.0.load(Ordering::SeqCst) > before);
        assert_eq!(driver.0.load(Ordering::SeqCst), 2);
        assert!(matches!(
            worker.poll_job_notified(&mut cx),
            Poll::Ready(Ok(None))
        ));
    }

    /// Cancellation policy for the generic client lifecycle tests.
    #[derive(Clone)]
    struct ClientScope(crate::cancel::Cancellation);
    impl crate::Scope for ClientScope {
        /// Preserve offload identity errors alongside portable runtime failures.
        type Error = super::Error;

        /// Reject canceled admission without ending accepted work.
        fn check(&self) -> Result<(), Self::Error> {
            if self.0.is_canceled() {
                Err(crate::Error::Canceled.into())
            } else {
                Ok(())
            }
        }

        /// Register wakes for cancellation independently of completion delivery.
        fn cancel_token(&self) -> Option<&crate::CancelToken> {
            Some(self.0.token())
        }
    }

    /// Accepted cancellation and detached delivery both retain payloads until reap.
    #[test]
    fn client_and_worker_loops_preserve_completion_fences_and_last_budget_publication() {
        use std::future::Future;
        for detach in [false, true] {
            let (port, mut worker) = pair(7, 1);
            let client =
                super::Client::<Id, Message, ClientScope>::new(NonZeroUsize::new(1).unwrap());
            let scope = ClientScope(crate::cancel::Cancellation::new().unwrap());
            let drops = Arc::new(AtomicUsize::new(0));
            let mut operation = Box::pin(client.execute(
                &port,
                &scope,
                std::time::Instant::now(),
                |sequence| Id(1, 7, sequence),
                |permit| Message {
                    payload: Payload(drops.clone()),
                    result: Ok(42),
                    permit,
                },
                |_| {},
            ));
            let mut cx = Context::from_waker(futures::task::noop_waker_ref());
            assert!(operation.as_mut().poll(&mut cx).is_pending());
            scope.0.cancel().unwrap();
            assert!(operation.as_mut().poll(&mut cx).is_pending());
            assert_eq!(port.outstanding(), 1);
            assert_eq!(drops.load(Ordering::SeqCst), 0);
            let mut operation = Some(operation);
            if detach {
                drop(operation.take());
            }
            let mut executor = super::Worker::default();
            executor.poll(&mut worker, &mut cx, 0, |job| job).unwrap();
            assert_eq!(drops.load(Ordering::SeqCst), 0);
            executor.poll(&mut worker, &mut cx, 1, |job| job).unwrap();
            let mut observations = 0;
            client
                .poll_budgeted(&port, 1, |completion| {
                    assert_eq!(completion.result, Ok(42));
                    observations += 1;
                })
                .unwrap();
            assert_eq!(observations, 1, "last-budget completion was published");
            if let Some(mut operation) = operation {
                assert!(matches!(
                    operation.as_mut().poll(&mut cx),
                    Poll::Ready(Err(Error::Runtime(crate::Error::Canceled)))
                ));
            }
            assert_eq!(port.outstanding(), 0);
            assert_eq!(drops.load(Ordering::SeqCst), 1);
            assert!(client.is_empty());
            port.close_submissions();
            executor.poll(&mut worker, &mut cx, 1, |job| job).unwrap();
            assert!(executor.is_drained());
        }
    }

    /// A cooperating helper takes jobs without a waker and sees pending work first.
    #[test]
    fn worker_try_job_reports_backlog_without_registering() {
        let (client, mut worker) = pair(7, 2);
        let drops = Arc::new(AtomicUsize::new(0));
        assert!(!worker.has_jobs());
        assert!(worker.try_job().unwrap().is_none());
        for sequence in 1..=2 {
            assert!(
                client
                    .try_submit(message(&client, sequence, &drops), |_| {})
                    .is_ok()
            );
        }
        assert!(worker.has_jobs());
        let first = worker.try_job().unwrap().unwrap();
        assert_eq!(first.permit().id().2, 1);
        assert!(worker.has_jobs());
        let second = worker.try_job().unwrap().unwrap();
        assert_eq!(second.permit().id().2, 2);
        assert!(!worker.has_jobs());
        assert!(worker.complete(second).is_ok());
        assert!(worker.complete(first).is_ok());
        assert!(client.receive().unwrap().is_some());
        assert!(client.receive().unwrap().is_some());
    }

    /// A drain that stops at its budget asks the driver for another turn, since
    /// the producer's wake for the remaining completions may already be spent.
    #[test]
    fn client_budget_exhaustion_rewakes_driver() {
        let (port, mut worker) = pair(7, 3);
        let client = super::Client::<Id, Message, ClientScope>::new(NonZeroUsize::new(3).unwrap());
        let drops = Arc::new(AtomicUsize::new(0));
        for sequence in 1..=3 {
            assert!(
                port.try_submit(message(&port, sequence, &drops), |_| {})
                    .is_ok()
            );
            let job = dequeue(&mut worker);
            assert!(worker.complete(job).is_ok());
        }
        let (count, waker) = wake_counter();
        let mut observed = 0;

        port.register_driver(&waker);
        client.poll_budgeted(&port, 0, |_| observed += 1).unwrap();
        assert_eq!(observed, 0);
        assert_eq!(
            count.0.load(Ordering::SeqCst),
            0,
            "a zero budget delivers nothing"
        );

        client.poll_budgeted(&port, 2, |_| observed += 1).unwrap();
        assert_eq!(observed, 2);
        assert_eq!(
            count.0.swap(0, Ordering::SeqCst),
            1,
            "completions may remain"
        );

        port.register_driver(&waker);
        client.poll_budgeted(&port, 2, |_| observed += 1).unwrap();
        assert_eq!(observed, 3);
        assert_eq!(
            count.0.load(Ordering::SeqCst),
            0,
            "queue drained below budget"
        );
        assert_eq!(port.outstanding(), 0);
        assert_eq!(drops.load(Ordering::SeqCst), 3);
    }

    /// Failed completion publication retains its payload rather than dropping ownership.
    #[test]
    fn worker_loop_retains_rejected_completion() {
        let (port, mut worker) = pair(7, 1);
        let drops = Arc::new(AtomicUsize::new(0));
        assert!(port.try_submit(message(&port, 1, &drops), |_| {}).is_ok());
        drop(port);
        let mut executor = super::Worker::default();
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert_eq!(
            executor.poll(&mut worker, &mut cx, 1, |job| job),
            Err(Error::Runtime(crate::Error::Unavailable))
        );
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        assert!(!executor.is_drained());
        assert!(executor.pending.is_some());
        drop(executor);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    use super::*;

    /// Bulk abandonment detaches every completed owner before any destructor runs.
    #[test]
    fn abandon_all_detaches_completed_entries_before_reentrant_destruction() {
        /// Completion whose destructor verifies batch removal before mutating reentry.
        struct Reenter {
            id: u64,

            waiters: std::rc::Weak<Waiters<u64, Reenter>>,

            dropped: Rc<RefCell<Vec<u64>>>,
        }

        impl Drop for Reenter {
            /// Check retained unfenced work and reenter the now-unborrowed registry.
            fn drop(&mut self) {
                let waiters = self.waiters.upgrade().unwrap();
                assert_eq!(waiters.len(), 1, "only unfenced work may remain");
                assert!(waiters.entries.borrow().get(&3).unwrap().abandoned);
                self.dropped.borrow_mut().push(self.id);
                waiters.register(99, Waker::noop());
                waiters.remove(99);
            }
        }
        let waiters = Rc::new(Waiters::default());
        let dropped = Rc::new(RefCell::new(Vec::new()));
        for id in [3, 2, 1] {
            waiters.register(id, Waker::noop());
            if id != 3 {
                waiters.deliver(
                    id,
                    Reenter {
                        id,
                        waiters: Rc::downgrade(&waiters),
                        dropped: dropped.clone(),
                    },
                );
            }
        }
        waiters.abandon_all();
        assert_eq!(*dropped.borrow(), [1, 2]);
        waiters.abandon_all();
        assert_eq!(*dropped.borrow(), [1, 2], "repeated abandonment is inert");
        assert_eq!(waiters.len(), 1, "unfenced work remains registered");
    }

    thread_local! {
        static CALLBACK: RefCell<Option<Box<dyn Fn()>>> = RefCell::new(None);
    }

    /// Run the current thread's raw-waker callback, if installed.
    fn callback() {
        CALLBACK.with(|callback| {
            if let Some(callback) = &*callback.borrow() {
                callback();
            }
        });
    }

    /// Build a stateless raw waker that inspects only the executing thread's hook.
    fn callback_waker() -> Waker {
        use std::task::{RawWaker, RawWakerVTable};

        /// Invoke the clone hook and return another stateless raw waker.
        unsafe fn clone(_: *const ()) -> RawWaker {
            callback();
            RawWaker::new(std::ptr::null(), &VTABLE)
        }

        /// Invoke the hook for owned wakes, borrowed wakes, or destruction.
        unsafe fn wake(_: *const ()) {
            callback();
        }

        static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, wake, wake, wake);
        unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) }
    }

    /// Clear the installed hook when its test scope ends.
    struct CallbackGuard;

    impl Drop for CallbackGuard {
        /// Destroy the hook after releasing the thread-local mutable borrow.
        fn drop(&mut self) {
            CALLBACK.with(|hook| {
                let old = hook.borrow_mut().take();
                drop(old);
            });
        }
    }

    /// Install a thread-local callback for the duration of the returned guard.
    fn on_callback(hook: impl Fn() + 'static) -> CallbackGuard {
        CALLBACK.with(|callback| *callback.borrow_mut() = Some(Box::new(hook)));
        CallbackGuard
    }

    /// Queue callbacks and rejected scopes are destroyed outside admission borrows.
    #[test]
    fn admission_raw_waker_and_scope_destructors_reenter_without_borrows() {
        /// Scope that invokes the callback and counts its destruction.
        struct ScopeHook(Rc<Cell<usize>>);

        impl Drop for ScopeHook {
            /// Reenter the queue before recording scope release.
            fn drop(&mut self) {
                callback();
                self.0.set(self.0.get() + 1);
            }
        }
        let queue = Rc::new(AdmissionQueue::new(NonZeroUsize::new(2).unwrap()));
        let reenter = queue.clone();
        let calls = Rc::new(Cell::new(0));
        let count = calls.clone();
        let _hook = on_callback(move || {
            assert!(reenter.pending.try_borrow_mut().is_ok());
            reenter.wake_if(0, |_| false);
            count.set(count.get() + 1);
        });
        let drops = Rc::new(Cell::new(0));
        let waker = callback_waker();
        let mut cx = Context::from_waker(&waker);
        let first = queue
            .enter(ScopeHook(drops.clone()), std::time::Instant::now(), &cx)
            .unwrap();
        let second = queue
            .enter(ScopeHook(drops.clone()), std::time::Instant::now(), &cx)
            .unwrap();
        assert!(matches!(
            queue.enter(ScopeHook(drops.clone()), std::time::Instant::now(), &cx),
            Err(crate::Error::Overloaded)
        ));
        assert!(first.poll(&mut cx, |_| Poll::<()>::Pending).is_pending());
        assert!(
            second
                .poll(&mut cx, |_| -> Poll<()> { panic!("tail reserved") })
                .is_pending()
        );
        queue.wake_if(2, |_| {
            callback();
            true
        });
        drop(first);
        drop(second);
        assert!(queue.is_empty());
        assert_eq!(drops.get(), 3);
        assert!(calls.get() >= 10, "clone/drop/wake hooks must all execute");
    }

    /// Registry operations release their borrow before raw-waker callbacks run.
    #[test]
    fn registry_raw_waker_clone_drop_and_wake_allow_mutating_reentry() {
        let waiters = Rc::new(Waiters::<u64, ()>::default());
        let reenter = waiters.clone();
        let calls = Rc::new(Cell::new(0));
        let count = calls.clone();
        let _hook = on_callback(move || {
            reenter.register(99, futures::task::noop_waker_ref());
            reenter.remove(99);
            count.set(count.get() + 1);
        });
        let waker = callback_waker();
        let mut cx = Context::from_waker(&waker);
        waiters.register(1, &waker);
        assert_eq!(
            waiters.try_register(1, &waker),
            Err(crate::Error::AlreadyExists)
        );
        assert!(waiters.poll_result(1, &mut cx).is_pending());
        waiters.deliver(1, ());
        assert_eq!(waiters.poll_result(1, &mut cx), Poll::Ready(Ok(())));
        waiters.register(2, &waker);
        waiters.worker_closed(1, false);
        waiters.abandon(2);
        waiters.deliver(2, ());
        waiters.register(3, &waker);
        waiters.deliver(3, ());
        waiters.abandon_all();
        assert!(waiters.is_empty());
        assert!(calls.get() >= 10);
    }

    /// Completion polling and consumption remain ownership-safe under callback reentry.
    #[test]
    fn client_completion_callbacks_can_receive_and_poll_reentrantly() {
        let (client, mut worker) = pair(7, 2);
        let client = Rc::new(client);
        let reenter = client.clone();
        let calls = Rc::new(Cell::new(0));
        let count = calls.clone();
        let _hook = on_callback(move || {
            // Nested receive may consume a different completion; the outer receive
            // has already advanced its cursor before waking the producer.
            drop(reenter.receive().unwrap());
            let _ =
                reenter.poll_completion(&mut Context::from_waker(futures::task::noop_waker_ref()));
            count.set(count.get() + 1);
        });
        let waker = callback_waker();
        let mut cx = Context::from_waker(&waker);
        assert!(client.poll_completion(&mut cx).is_pending());
        let drops = Arc::new(AtomicUsize::new(0));
        for sequence in 1..=2 {
            assert!(worker.complete(message(&client, sequence, &drops)).is_ok());
        }
        // Register a producer capacity callback directly to cover receive's wake.
        let _ = worker.completions.poll_ready(&mut cx);
        drop(client.receive().unwrap());
        assert!(calls.get() > 0);
        assert_eq!(client.outstanding(), 0);
        assert_eq!(drops.load(Ordering::SeqCst), 2);
    }

    /// Duplicate work preserves the first owner and old guards cannot abandon replacements.
    #[test]
    fn duplicate_registration_and_delivery_preserve_first_owner_and_stale_guard_is_inert() {
        let waiters = Waiters::<u64, usize>::default();
        let waker = futures::task::noop_waker_ref();
        let old = waiters.register_guard(1, waker);
        assert_eq!(
            waiters.try_register(1, waker),
            Err(crate::Error::AlreadyExists)
        );
        waiters.deliver(1, 7);
        waiters.deliver(1, 9);
        let mut cx = Context::from_waker(waker);
        assert_eq!(waiters.poll_result(1, &mut cx), Poll::Ready(Ok(7)));
        let current = waiters.register_guard(1, waker);
        drop(old);
        waiters.deliver(1, 11);
        assert_eq!(waiters.poll_result(1, &mut cx), Poll::Ready(Ok(11)));
        drop(current);
    }

    /// Registration returns the inserted generation and exhaustion leaves no new entry.
    #[test]
    fn registration_generation_is_exact_and_exhaustion_is_atomic() {
        let waiters = Waiters::<u64, ()>::default();
        waiters.generation.set(u64::MAX - 2);
        let first = waiters.register_guard(1, Waker::noop());
        assert_eq!(first.generation, u64::MAX - 1);
        assert_eq!(
            waiters.try_register(1, Waker::noop()),
            Err(crate::Error::AlreadyExists)
        );
        assert_eq!(waiters.generation.get(), first.generation);
        let last = waiters.register_guard(2, Waker::noop());
        assert_eq!(last.generation, u64::MAX);
        for _ in 0..2 {
            assert_eq!(
                waiters.try_register(3, Waker::noop()),
                Err(crate::Error::Unavailable)
            );
            assert_eq!(waiters.generation.get(), u64::MAX);
            assert_eq!(waiters.len(), 2);
        }
        drop((first, last));
        assert_eq!(
            waiters.len(),
            2,
            "abandonment retains unfenced registrations"
        );
        waiters.deliver(1, ());
        waiters.deliver(2, ());
        assert!(waiters.is_empty());
    }

    /// Fenced worker loss wakes bulk-abandoned pending delivery outside registry borrows.
    #[test]
    fn worker_loss_wakes_bulk_abandoned_pending_results() {
        let waiters = Rc::new(Waiters::<u64, ()>::default());
        let (count, waker) = wake_counter();
        waiters.register(7, &waker);
        let mut cx = Context::from_waker(&waker);
        assert!(waiters.poll_result(7, &mut cx).is_pending());
        waiters.abandon_all();
        waiters.worker_closed(1, false);
        waiters.worker_closed(0, true);
        assert_eq!(count.0.load(Ordering::SeqCst), 0);
        assert_eq!(waiters.len(), 1);
        waiters.worker_closed(1, true);
        assert_eq!(count.0.load(Ordering::SeqCst), 1);
        assert_eq!(
            waiters.poll_result(7, &mut cx),
            Poll::Ready(Err(crate::Error::Canceled))
        );

        let waker = callback_waker();
        waiters.register(8, &waker);
        assert!(
            waiters
                .poll_result(8, &mut Context::from_waker(&waker))
                .is_pending()
        );
        waiters.abandon_all();
        let reenter = waiters.clone();
        let _hook = on_callback(move || {
            assert!(reenter.entries.try_borrow_mut().is_ok());
            assert!(reenter.is_empty());
        });
        waiters.worker_closed(1, true);
    }

    /// Worker-loss inspection spends its budget on every visited entry, not only matches.
    #[test]
    fn worker_loss_bounds_inspection_not_just_matching_removals() {
        let waiters = Waiters::<u64, ()>::default();
        let (count, waker) = wake_counter();
        for id in 0..100 {
            waiters.register(id, &waker);
        }
        waiters.abandon(99);
        waiters.worker_closed(0, true);
        assert_eq!(waiters.cursor.get(), None);
        for id in 0..99 {
            waiters.worker_closed(1, true);
            assert_eq!(waiters.cursor.get(), Some(id));
            assert_eq!(waiters.len(), 100);
        }
        assert_eq!(count.0.load(Ordering::SeqCst), 99);
        waiters.worker_closed(1, true);
        assert_eq!(waiters.len(), 99);
    }

    /// Discarded completion destructors may safely mutate the delivery registry.
    #[test]
    fn result_destructors_can_reenter_delivery_registry() {
        use std::rc::{Rc, Weak};

        /// Completion that removes an unrelated registry entry on destruction.
        struct Reenter(Weak<Waiters<u64, Reenter>>);

        impl Drop for Reenter {
            /// Reenter the registry after the outer operation releases its borrow.
            fn drop(&mut self) {
                self.0.upgrade().unwrap().remove(99);
            }
        }
        let waiters = Rc::new(Waiters::default());
        let waker = futures::task::noop_waker_ref();
        waiters.register(1, waker);
        waiters.deliver(1, Reenter(Rc::downgrade(&waiters)));
        waiters.deliver(1, Reenter(Rc::downgrade(&waiters)));
        waiters.abandon_all();
        assert!(waiters.is_empty());
    }

    /// Atomic wake counter whose value tests may reset between lifecycle transitions.
    struct WakeCount(AtomicUsize);

    impl std::task::Wake for WakeCount {
        /// Record an owned wake notification.
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Return shared wake instrumentation and a waker using that counter.
    fn wake_counter() -> (Arc<WakeCount>, Waker) {
        let count = Arc::new(WakeCount(AtomicUsize::new(0)));
        let waker = Waker::from(count.clone());
        (count, waker)
    }

    /// Only the FIFO head reserves capacity, and dropping its guard leaves credit owned.
    #[test]
    fn admission_fifo_refreshes_head_wake_and_drop_unblocks_next_without_releasing_credit() {
        let (client, _worker) = pair(7, 1);
        let blocker = reserve(&client, 0);
        let pending = AdmissionQueue::new(NonZeroUsize::new(2).unwrap());
        let (old, old_wake) = wake_counter();
        let (head, head_wake) = wake_counter();
        let (next, next_wake) = wake_counter();
        let mut old_cx = Context::from_waker(&old_wake);
        let mut head_cx = Context::from_waker(&head_wake);
        let mut next_cx = Context::from_waker(&next_wake);
        let first = pending
            .enter((), std::time::Instant::now(), &old_cx)
            .unwrap();
        let second = pending
            .enter((), std::time::Instant::now(), &next_cx)
            .unwrap();
        assert!(matches!(
            pending.enter((), std::time::Instant::now(), &next_cx),
            Err(crate::Error::Overloaded)
        ));
        assert_eq!(pending.sequence.get(), 2);
        assert!(
            first
                .poll(&mut old_cx, |cx| client
                    .poll_reserve(cx, Id(1, 7, first.sequence())))
                .is_pending()
        );
        assert!(
            first
                .poll(&mut head_cx, |cx| client
                    .poll_reserve(cx, Id(1, 7, first.sequence())))
                .is_pending()
        );
        assert!(
            second
                .poll(&mut next_cx, |_| -> Poll<()> { panic!("FIFO overtaken") })
                .is_pending()
        );
        drop(blocker);
        assert_eq!(old.0.load(Ordering::SeqCst), 0);
        assert_eq!(head.0.swap(0, Ordering::SeqCst), 1);
        assert_eq!(next.0.load(Ordering::SeqCst), 0);
        let permit = match first.poll(&mut head_cx, |cx| {
            client.poll_reserve(cx, Id(1, 7, first.sequence()))
        }) {
            Poll::Ready(Ok(permit)) => permit,
            _ => panic!("head must reserve"),
        };
        drop(first);
        assert_eq!(next.0.swap(0, Ordering::SeqCst), 1);
        assert_eq!(
            client.outstanding(),
            1,
            "FIFO guard never owns accepted credit"
        );
        assert!(
            second
                .poll(&mut next_cx, |cx| client
                    .poll_reserve(cx, Id(1, 7, second.sequence())))
                .is_pending()
        );
        drop(permit);
        assert_eq!(next.0.swap(0, Ordering::SeqCst), 1);
        assert!(matches!(
            second.poll(&mut next_cx, |cx| client
                .poll_reserve(cx, Id(1, 7, second.sequence()))),
            Poll::Ready(Ok(_))
        ));
        drop(second);
        assert!(pending.is_empty());
    }

    /// Cancellation and drop remove only their own pending entry without reusing sequences.
    #[test]
    fn pending_future_cancellation_and_drop_remove_only_their_fifo_entry() {
        use std::{future::Future, rc::Rc};
        let pending = AdmissionQueue::new(NonZeroUsize::new(2).unwrap());
        let canceled = Rc::new(Cell::new(false));
        let (first_count, first_wake) = wake_counter();
        let (next_count, next_wake) = wake_counter();
        let mut first_cx = Context::from_waker(&first_wake);
        let mut next_cx = Context::from_waker(&next_wake);
        let wait = |scope: Rc<Cell<bool>>| {
            let pending = &pending;
            async move {
                let guard = futures::future::poll_fn(|cx| {
                    Poll::Ready(pending.enter(scope.clone(), std::time::Instant::now(), cx))
                })
                .await?;
                futures::future::poll_fn(|cx| {
                    if scope.get() {
                        return Poll::Ready(Err(crate::Error::Canceled));
                    }
                    guard.poll(cx, |_| Poll::<crate::Result<()>>::Pending)
                })
                .await
            }
        };
        let mut first = Box::pin(wait(canceled.clone()));
        let mut second = Box::pin(wait(Rc::new(Cell::new(false))));
        assert!(first.as_mut().poll(&mut first_cx).is_pending());
        assert!(second.as_mut().poll(&mut next_cx).is_pending());
        canceled.set(true);
        pending.wake_if(2, |scope| scope.get());
        assert_eq!(first_count.0.load(Ordering::SeqCst), 1);
        assert_eq!(next_count.0.load(Ordering::SeqCst), 0);
        assert!(matches!(
            first.as_mut().poll(&mut first_cx),
            Poll::Ready(Err(crate::Error::Canceled))
        ));
        assert_eq!(pending.len(), 1);
        assert_eq!(next_count.0.load(Ordering::SeqCst), 1);
        let third = pending
            .enter(
                Rc::new(Cell::new(false)),
                std::time::Instant::now(),
                &first_cx,
            )
            .unwrap();
        assert_eq!(third.sequence(), 3, "canceled sequence is not reused");
        drop(third); // Tail drop retains the head and wakes it.
        assert_eq!(pending.len(), 1);
        assert_eq!(next_count.0.load(Ordering::SeqCst), 2);
        drop(second);
        assert!(pending.is_empty());
        assert_eq!(pending.sequence.get(), 3);
    }

    /// Saturation and exhausted sequence space do not insert or wrap admission identities.
    #[test]
    fn admission_sequence_exhaustion_never_wraps_or_inserts() {
        let pending = AdmissionQueue::new(NonZeroUsize::new(1).unwrap());
        let cx = Context::from_waker(futures::task::noop_waker_ref());
        pending.sequence.set(u64::MAX - 1);
        let last = pending.enter((), std::time::Instant::now(), &cx).unwrap();
        assert_eq!(last.sequence(), u64::MAX);
        assert!(matches!(
            pending.enter((), std::time::Instant::now(), &cx),
            Err(crate::Error::Overloaded)
        ));
        drop(last);
        for _ in 0..2 {
            assert!(matches!(
                pending.enter((), std::time::Instant::now(), &cx),
                Err(crate::Error::Unavailable)
            ));
            assert_eq!(pending.sequence.get(), u64::MAX);
            assert!(pending.is_empty());
        }
    }

    /// Closure wakes rotate within budget and cannot turn a closed pair into a reservation.
    #[test]
    fn pending_close_wakes_are_bounded_round_robin_and_cannot_reserve() {
        let (client, _worker) = pair(7, 1);
        let pending = AdmissionQueue::new(NonZeroUsize::new(2).unwrap());
        let (first_count, first_wake) = wake_counter();
        let (next_count, next_wake) = wake_counter();
        let mut first_cx = Context::from_waker(&first_wake);
        let next_cx = Context::from_waker(&next_wake);
        let first = pending
            .enter((), std::time::Instant::now(), &first_cx)
            .unwrap();
        let second = pending
            .enter((), std::time::Instant::now(), &next_cx)
            .unwrap();
        client.close_submissions();
        pending.wake_if(0, |_| panic!("zero budget inspected scope"));
        pending.wake_if(1, |_| client.submissions_closed());
        assert_eq!(first_count.0.load(Ordering::SeqCst), 1);
        assert_eq!(next_count.0.load(Ordering::SeqCst), 0);
        pending.wake_if(1, |_| client.submissions_closed());
        assert_eq!(next_count.0.load(Ordering::SeqCst), 1);
        assert!(matches!(
            first.poll(&mut first_cx, |cx| client
                .poll_reserve(cx, Id(1, 7, first.sequence()))),
            Poll::Ready(Err(Error::Runtime(crate::Error::Unavailable)))
        ));
        assert_eq!(client.outstanding(), 0);
        drop((first, second));
        pending.wake_if(usize::MAX, |_| panic!("empty queue inspected scope"));
    }

    /// Abandonment retains accepted credit until execution supplies a fenced completion.
    #[test]
    fn accepted_registration_drop_fences_until_reap_and_completed_drop_reclaims() {
        let (client, _worker) = pair(7, 1);
        let drops = Arc::new(AtomicUsize::new(0));
        let waiters = Waiters::default();
        let waker = futures::task::noop_waker_ref();
        let id = Id(1, 7, 1);
        let registration = waiters.register_guard(id, waker);
        let completion = message(&client, 1, &drops);
        drop(registration);
        assert_eq!(waiters.len(), 1);
        assert_eq!(client.outstanding(), 1);
        waiters.deliver(id, completion);
        assert!(waiters.is_empty());
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        let id = Id(1, 7, 2);
        let registration = waiters.register_guard(id, waker);
        waiters.deliver(id, message(&client, 2, &drops));
        assert_eq!(client.outstanding(), 1);
        drop(registration);
        assert_eq!(client.outstanding(), 0);
        assert_eq!(drops.load(Ordering::SeqCst), 2);
        assert!(waiters.is_empty());
    }

    /// Test ticket containing owner, generation, and monotonically increasing sequence.
    #[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
    struct Id(u8, u64, u64);

    impl Identity for Id {
        /// Small application-owner identity used by the test pair.
        type Owner = u8;

        /// Return the test application owner.
        fn owner(self) -> u8 {
            self.0
        }

        /// Return the test pair generation.
        fn generation(self) -> u64 {
            self.1
        }

        /// Return this ticket's admission sequence.
        fn sequence(self) -> u64 {
            self.2
        }
    }

    /// Owned payload with an observable final release count.
    struct Payload(Arc<AtomicUsize>);

    impl Drop for Payload {
        /// Record payload release before the surrounding message releases its permit.
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Job and completion fixture that destroys payloads before admission credit.
    struct Message {
        payload: Payload,

        result: Result<usize, &'static str>,

        permit: Permit<Id>,
    }

    impl Reserved<Id> for Message {
        /// Borrow the permit that accompanies this message through execution.
        fn permit(&self) -> &Permit<Id> {
            &self.permit
        }
    }

    /// Client endpoint specialized for test messages.
    type Client = ClientPort<Id, Message, Message>;

    /// Worker endpoint specialized for test messages.
    type Worker = WorkerPort<Id, Message, Message>;

    /// Allocate a bounded test pair with a chosen generation.
    fn pair(generation: u64, capacity: usize) -> (Client, Worker) {
        try_pair(Id(1, generation, 0), NonZeroUsize::new(capacity).unwrap()).unwrap()
    }

    /// Reserve a test ticket immediately, failing if capacity is unexpectedly absent.
    fn reserve(client: &Client, sequence: u64) -> Permit<Id> {
        let id = Id(1, client.identity().1, sequence);
        match client.poll_reserve(
            &mut Context::from_waker(futures::task::noop_waker_ref()),
            id,
        ) {
            Poll::Ready(Ok(permit)) => permit,
            _ => panic!("expected reservation"),
        }
    }

    /// Construct a successful test message with its exact accepted permit.
    fn message(client: &Client, sequence: u64, drops: &Arc<AtomicUsize>) -> Message {
        Message {
            payload: Payload(drops.clone()),
            result: Ok(42),
            permit: reserve(client, sequence),
        }
    }

    /// Take an already-published job from the test worker.
    fn dequeue(worker: &mut Worker) -> Message {
        match worker.poll_job(&mut Context::from_waker(futures::task::noop_waker_ref())) {
            Poll::Ready(Ok(Some(job))) => job,
            _ => panic!("expected accepted job"),
        }
    }

    /// Both successful and failed execution retain admission credit through result drop.
    #[test]
    fn success_and_failure_keep_credit_through_consumption() {
        for outcome in [Ok(42), Err("execution failed")] {
            let (client, mut worker) = pair(7, 1);
            let drops = Arc::new(AtomicUsize::new(0));
            let mut cx = Context::from_waker(futures::task::noop_waker_ref());
            let waiters = Waiters::default();
            let job = message(&client, 1, &drops);
            let id = job.permit.id();
            waiters.register(id, cx.waker());
            assert!(client.try_submit(job, |_| {}).is_ok());
            let mut job = dequeue(&mut worker);
            job.result = outcome;
            assert!(client.poll_reserve(&mut cx, Id(1, 7, 2)).is_pending());
            assert!(worker.complete(job).is_ok());
            client.close_submissions();
            waiters.deliver(id, client.receive().unwrap().unwrap());
            assert_eq!(client.outstanding(), 1);
            let completion = match waiters.poll_result(id, &mut cx) {
                Poll::Ready(Ok(result)) => result,
                _ => panic!("expected completion"),
            };
            assert_eq!(completion.result, outcome);
            assert_eq!(completion.payload.0.load(Ordering::SeqCst), 0);
            assert_eq!(client.outstanding(), 1);
            drop(completion);
            assert_eq!(drops.load(Ordering::SeqCst), 1);
            assert_eq!(client.outstanding(), 0);
        }
    }

    /// Invalid ticket fields fail before charging any admission capacity.
    #[test]
    fn stale_owner_generation_and_sequence_never_debit_capacity() {
        let (client, _worker) = pair(7, 1);
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        for id in [Id(2, 7, 0), Id(1, 6, 0), Id(1, 8, 0)] {
            assert!(matches!(
                client.poll_reserve(&mut cx, id),
                Poll::Ready(Err(Error::Stale))
            ));
            assert_eq!(client.outstanding(), 0);
        }
        drop(reserve(&client, u64::MAX));
        for sequence in [0, u64::MAX] {
            assert!(matches!(
                client.poll_reserve(&mut cx, Id(1, 7, sequence)),
                Poll::Ready(Err(Error::Stale))
            ));
        }
        assert_eq!(client.outstanding(), 0);
    }

    /// Wrong-pair and closed submissions preserve the payload and skip publication hooks.
    #[test]
    fn wrong_pair_and_closed_submission_return_exact_owner_without_hook() {
        let (client, mut worker) = pair(7, 1);
        // Equal ticket fields still do not authorize crossing pair instances.
        let (other, mut other_worker) = pair(7, 1);
        let drops = Arc::new(AtomicUsize::new(0));
        let job = message(&client, 1, &drops);
        let failure = other
            .try_submit(job, |_| panic!("invalid pair hook"))
            .err()
            .unwrap();
        assert_eq!(failure.error, Error::Runtime(crate::Error::Unavailable));
        assert_eq!(failure.command.permit.id(), Id(1, 7, 1));
        assert!(client.try_submit(failure.command, |_| {}).is_ok());
        let failure = other_worker.complete(dequeue(&mut worker)).err().unwrap();
        assert_eq!(failure.error, Error::Stale);
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        assert!(worker.complete(failure.command).is_ok());
        drop(client.receive().unwrap());
        let job = message(&other, 1, &drops);
        other.close_submissions();
        let failure = other
            .try_submit(job, |_| panic!("closed pair hook"))
            .err()
            .unwrap();
        assert_eq!(failure.error, Error::Runtime(crate::Error::Unavailable));
        assert_eq!(other.outstanding(), 1);
        drop(failure);
        assert_eq!(other.outstanding(), 0);
        assert_eq!(drops.load(Ordering::SeqCst), 2);
    }

    /// Delivery abandonment cannot release accepted work or overwrite a newer identity.
    #[test]
    fn abandonment_waits_for_reap_and_stale_delivery_cannot_replace_waiter() {
        let (client, mut worker) = pair(7, 1);
        let drops = Arc::new(AtomicUsize::new(0));
        let waiters = Waiters::default();
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        let id = Id(1, 7, 1);
        let new_id = Id(1, 8, 1);
        waiters.register(id, cx.waker());
        assert!(
            client
                .try_submit(message(&client, 1, &drops), |_| {})
                .is_ok()
        );
        waiters.abandon(id);
        assert_eq!(waiters.len(), 1);
        assert_eq!(client.outstanding(), 1);
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        let completion = dequeue(&mut worker);
        assert!(worker.complete(completion).is_ok());
        waiters.deliver(id, client.receive().unwrap().unwrap());
        assert!(waiters.is_empty());
        assert_eq!(client.outstanding(), 0);
        waiters.register(new_id, cx.waker());
        waiters.deliver(id, message(&client, 2, &drops));
        assert!(waiters.poll_result(new_id, &mut cx).is_pending());
        assert_eq!(client.outstanding(), 0);
        assert_eq!(drops.load(Ordering::SeqCst), 2);
    }

    /// Worker destruction releases queued jobs while an executing owner retains its permit.
    #[test]
    fn worker_loss_fences_queued_but_not_executing_owners() {
        let (client, mut worker) = pair(7, 2);
        let drops = Arc::new(AtomicUsize::new(0));
        for sequence in 1..=2 {
            assert!(
                client
                    .try_submit(message(&client, sequence, &drops), |_| {})
                    .is_ok()
            );
        }
        let executing = dequeue(&mut worker);
        drop(worker);
        assert!(client.completions_closed());
        client.discard_closed();
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert_eq!(client.outstanding(), 1);
        drop(executing);
        assert_eq!(client.outstanding(), 0);
        assert_eq!(drops.load(Ordering::SeqCst), 2);
    }

    /// Implicit closure notifies the driver independently of the channel waiter.
    #[test]
    fn client_drop_wakes_distinct_worker_channel_and_capacity_waiters() {
        let (client, mut worker) = pair(7, 1);
        let permit = reserve(&client, 1);
        let (driver_count, driver_waker) = wake_counter();
        let (channel_count, channel_waker) = wake_counter();
        let (capacity_count, capacity_waker) = wake_counter();
        worker.register_driver(&driver_waker);
        let mut channel_cx = Context::from_waker(&channel_waker);
        assert!(worker.poll_job(&mut channel_cx).is_pending());
        assert!(
            client
                .poll_reserve(&mut Context::from_waker(&capacity_waker), Id(1, 7, 2))
                .is_pending()
        );
        assert_eq!(driver_count.0.load(Ordering::SeqCst), 0);
        assert_eq!(channel_count.0.load(Ordering::SeqCst), 0);
        assert_eq!(capacity_count.0.load(Ordering::SeqCst), 0);

        drop(client);

        assert!(permit.handoff.closed.load(Ordering::Acquire));
        assert_eq!(driver_count.0.load(Ordering::SeqCst), 1);
        assert_eq!(channel_count.0.load(Ordering::SeqCst), 1);
        assert_eq!(capacity_count.0.load(Ordering::SeqCst), 1);
        assert_eq!(permit.handoff.outstanding.load(Ordering::Acquire), 1);
        assert!(matches!(
            worker.poll_job(&mut channel_cx),
            Poll::Ready(Ok(None))
        ));
        drop(permit);
        assert_eq!(worker.handoff.outstanding.load(Ordering::Acquire), 0);
    }

    /// Client destruction closes publication without reclaiming accepted jobs.
    #[test]
    fn client_drop_leaves_accepted_jobs_drainable_before_eof() {
        let (client, mut worker) = pair(7, 2);
        let drops = Arc::new(AtomicUsize::new(0));
        for sequence in 1..=2 {
            assert!(
                client
                    .try_submit(message(&client, sequence, &drops), |_| {})
                    .is_ok()
            );
        }
        drop(client);
        assert!(worker.handoff.closed.load(Ordering::Acquire));
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        for sequence in 1..=2 {
            let job = dequeue(&mut worker);
            assert_eq!(job.permit.id(), Id(1, 7, sequence));
            assert_eq!(
                worker.handoff.outstanding.load(Ordering::Acquire),
                3 - sequence as usize
            );
            drop(job);
        }
        assert!(matches!(
            worker.poll_job(&mut Context::from_waker(Waker::noop())),
            Poll::Ready(Ok(None))
        ));
        assert_eq!(drops.load(Ordering::SeqCst), 2);
        assert_eq!(worker.handoff.outstanding.load(Ordering::Acquire), 0);
    }

    /// Closure rejects held permits and new reservations while accepted work drains.
    #[test]
    fn close_submissions_rejects_reserved_and_new_work_but_preserves_accepted_jobs() {
        let (client, mut worker) = pair(7, 2);
        let drops = Arc::new(AtomicUsize::new(0));
        assert!(
            client
                .try_submit(message(&client, 1, &drops), |_| {})
                .is_ok()
        );
        let reserved = message(&client, 2, &drops);
        client.close_submissions();
        client.close_submissions();
        assert!(client.submissions_closed());
        let failure = client
            .try_submit(reserved, |_| {
                panic!("closed submission ran publication hook")
            })
            .err()
            .unwrap();
        assert_eq!(failure.error, Error::Runtime(crate::Error::Unavailable));
        assert_eq!(failure.command.permit.id(), Id(1, 7, 2));
        assert_eq!(client.outstanding(), 2);
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        drop(failure);
        assert!(matches!(
            client.poll_reserve(&mut Context::from_waker(Waker::noop()), Id(1, 7, 3)),
            Poll::Ready(Err(Error::Runtime(crate::Error::Unavailable)))
        ));
        assert_eq!(client.outstanding(), 1);
        let job = dequeue(&mut worker);
        assert_eq!(job.permit.id(), Id(1, 7, 1));
        assert!(matches!(
            worker.poll_job(&mut Context::from_waker(Waker::noop())),
            Poll::Ready(Ok(None))
        ));
        assert!(worker.complete(job).is_ok());
        let completion = client.receive().unwrap().unwrap();
        assert_eq!(completion.permit.id(), Id(1, 7, 1));
        assert_eq!(client.outstanding(), 1);
        drop(completion);
        assert_eq!(client.outstanding(), 0);
        assert_eq!(drops.load(Ordering::SeqCst), 2);
    }

    /// A completion rejected after client destruction returns its exact payload owner.
    #[test]
    fn completion_after_client_drop_returns_owner() {
        let (client, mut worker) = pair(7, 1);
        let drops = Arc::new(AtomicUsize::new(0));
        assert!(
            client
                .try_submit(message(&client, 1, &drops), |_| {})
                .is_ok()
        );
        let job = dequeue(&mut worker);
        drop(client);
        let failure = worker.complete(job).err().unwrap();
        assert_eq!(failure.error, Error::Runtime(crate::Error::Unavailable));
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        drop(failure);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    /// Bulk abandonment releases completed owners but requires a fence for unfinished jobs.
    #[test]
    fn cancel_all_releases_only_completed_owners_and_cleanup_is_bounded() {
        let (client, _worker) = pair(7, 2);
        let drops = Arc::new(AtomicUsize::new(0));
        let waiters = Waiters::default();
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        for sequence in 1..=3 {
            waiters.register(Id(1, 7, sequence), cx.waker());
        }
        waiters.deliver(Id(1, 7, 1), message(&client, 1, &drops));
        let executing = message(&client, 2, &drops);
        waiters.abandon_all();
        assert_eq!(waiters.len(), 2);
        assert_eq!(client.outstanding(), 1);
        assert!(matches!(
            waiters.poll_result(Id(1, 7, 1), &mut cx),
            Poll::Ready(Err(crate::Error::Canceled))
        ));
        waiters.worker_closed(1, false);
        assert_eq!(waiters.len(), 2);
        drop(executing);
        waiters.worker_closed(1, true);
        assert_eq!(waiters.len(), 1);
        waiters.worker_closed(1, true);
        assert!(waiters.is_empty());
        assert_eq!(drops.load(Ordering::SeqCst), 2);
    }

    /// Submission, completion, consumption, and closure notify their registered drivers.
    #[test]
    fn capacity_and_driver_wakes_cover_publication_consumption_and_close() {
        let (client, mut worker) = pair(7, 1);
        let (count, waker) = wake_counter();
        let mut cx = Context::from_waker(&waker);
        let drops = Arc::new(AtomicUsize::new(0));
        worker.register_driver(&waker);
        client.register_driver(&waker);
        assert!(
            client
                .try_submit(message(&client, 1, &drops), |_| {})
                .is_ok()
        );
        assert!(count.0.swap(0, Ordering::SeqCst) > 0);
        let job = dequeue(&mut worker);
        assert!(client.poll_reserve(&mut cx, Id(1, 7, 2)).is_pending());
        assert!(worker.complete(job).is_ok());
        assert!(count.0.swap(0, Ordering::SeqCst) > 0);
        drop(client.receive().unwrap());
        assert!(count.0.swap(0, Ordering::SeqCst) > 0);
        drop(client.poll_reserve(&mut cx, Id(1, 7, 2)));
        worker.register_driver(&waker);
        client.close_submissions();
        assert!(count.0.load(Ordering::SeqCst) > 0);
        assert!(matches!(worker.poll_job(&mut cx), Poll::Ready(Ok(None))));
    }
}
