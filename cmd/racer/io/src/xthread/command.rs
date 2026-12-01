//! Bounded owned command handoffs. Cancellation is notification, never a completion fence.
/// Explicit local execution of accepted mailbox commands.
pub mod executor;

use crate::{CancelWait, Error, Result, Scope};
use futures::task::AtomicWaker;
use std::{
    collections::VecDeque,
    future::Future,
    pin::Pin,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Context, Poll, Waker},
};

/// Completed work and its retained application budget.
pub struct Completion<V, B> {
    /// Caller-defined result, independent of mailbox delivery status.
    pub value: V,

    /// Budget retained through execution and transferred to the consumer.
    pub budget: Option<B>,
}

/// Owned command queue with capacity shared by commands and unread receipts.
/// Credits do not retain the mailbox, so queued commands cannot form a cycle.
/// Active work must be fenced by the caller; mailbox drop is not an I/O fence.
pub struct Mailbox<W, V, B, S: Scope> {
    capacity: usize,

    state: Mutex<State<W, V, B, S>>,

    credits: Arc<Credits>,
}

/// The driver must retain the permit until actual completion, even on cancel.
pub struct Command<W, V, B, S: Scope> {
    /// Caller-assigned identity accepted by the reply exactly once.
    pub generation: u64,

    /// Work whose ownership was transferred on admission.
    pub work: W,

    /// Original caller policy, retained independently of the receipt.
    pub scope: S,

    /// Application capacity retained through execution.
    pub budget: Option<B>,

    /// Destination for the generation-checked completion.
    pub reply: Arc<Reply<V, B>>,

    /// Execution owner; retain every clone until external resources are safe.
    pub permit: Arc<Producer<V, B>>,
}

/// Consumer-side future whose drop abandons delivery, not accepted work.
/// Use [`Self::poll_completion`] when cancellation must not end the wait early.
pub struct Receipt<W, V, B, S: Scope> {
    reply: Arc<Reply<V, B>>,

    scope: S,

    cancellation: Option<CancelWait>,

    permit: Arc<Permit>,

    work: std::marker::PhantomData<fn() -> W>,
}

/// A generation-checked, one-shot result slot shared by producer and receipt.
pub struct Reply<V, B> {
    generation: u64,

    abandoned: AtomicBool,

    state: Mutex<ReplyState<V, B>>,
}

/// Keep this owner through execution and drop only after resources are fenced.
/// Its loss terminates delivery; it is not itself an I/O fence.
pub struct Producer<V, B> {
    reply: Arc<Reply<V, B>>,

    credit: Arc<Permit>,
}

/// A completion targeted another generation or a reply that already finished.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StaleCompletion;

impl<W, V, B, S: Scope> Mailbox<W, V, B, S> {
    /// Create an uninstalled mailbox with a positive accepted-work capacity.
    pub fn new(capacity: usize) -> Result<Self> {
        if capacity == 0 {
            return Err(Error::InvalidConfiguration);
        }
        Ok(Self {
            capacity,
            state: Mutex::new(State {
                admission: Admission::Uninstalled,
                queue: VecDeque::new(),
            }),
            credits: Arc::new(Credits {
                outstanding: AtomicUsize::new(0),
                draining: AtomicBool::new(false),
                waker: AtomicWaker::new(),
            }),
        })
    }

    /// Enable admission once; a closed mailbox cannot be reinstalled.
    pub fn install(&self) -> Result<()> {
        let mut state = lock(&self.state);
        if state.admission != Admission::Uninstalled {
            return Err(Error::InvalidConfiguration);
        }
        state.admission = Admission::Open;
        Ok(())
    }

    /// Permanently close admission without discarding queued or executing work.
    /// Capacity releases notify the driver once a drain may be waiting for them.
    pub fn stop_admission(&self) {
        let mut state = lock(&self.state);
        state.admission = Admission::Closed;
        // Publish drain state before the drainer rechecks outstanding after
        // registering its waker. Releases pair with this store using SeqCst.
        self.credits.draining.store(true, Ordering::SeqCst);
    }

    /// Count capacity retained by accepted commands and unread receipts.
    pub fn outstanding(&self) -> usize {
        // SeqCst pairs with Permit::release: either this load observes the
        // decrement or the release observes draining and wakes the drainer.
        self.credits.outstanding.load(Ordering::SeqCst)
    }

    /// Close admission and detach only when all retained capacity has returned.
    pub fn uninstall(&self) -> Result<()> {
        let mut state = lock(&self.state);
        state.admission = Admission::Closed;
        self.credits.draining.store(true, Ordering::SeqCst);
        if self.outstanding() != 0 {
            return Err(Error::Unavailable);
        }
        Ok(())
    }

    /// The caller allocates generations, allowing a shared sequence with other
    /// application identities. Each reply accepts only its own generation once.
    pub fn submit(
        self: &Arc<Self>,
        generation: u64,
        work: W,
        scope: &S,
        budget: Option<B>,
    ) -> Result<Receipt<W, V, B, S>, S::Error> {
        scope.check()?;
        let cancellation = scope.cancel_wait();
        // Clone all caller policy before reserving credit or taking a lock.
        let command_scope = scope.clone();
        let receipt_scope = scope.clone();
        let queued_scope = Arc::new(scope.clone());
        let mut state = lock(&self.state);
        if state.admission != Admission::Open {
            drop(state);
            return Err(Error::Unavailable.into());
        }
        if self.outstanding() >= self.capacity {
            drop(state);
            return Err(Error::Overloaded.into());
        }
        if state.queue.try_reserve(1).is_err() {
            drop(state);
            return Err(Error::Overloaded.into());
        }
        self.credits.outstanding.fetch_add(1, Ordering::AcqRel);
        let permit = Arc::new(Permit {
            credits: self.credits.clone(),
            released: AtomicBool::new(false),
        });
        let reply = Arc::new(Reply::new(generation));
        let producer = Arc::new(Producer {
            reply: reply.clone(),
            credit: permit.clone(),
        });
        state.queue.push_back((
            queued_scope,
            Command {
                generation,
                work,
                scope: command_scope,
                budget,
                reply: reply.clone(),
                permit: producer,
            },
        ));
        drop(state);
        self.credits.waker.wake();
        Ok(Receipt {
            reply,
            scope: receipt_scope,
            cancellation,
            permit,
            work: std::marker::PhantomData,
        })
    }

    /// Replace the driver's work, abandonment, and drain notification waker
    /// before checking.
    pub fn register(&self, waker: &Waker) {
        self.credits.waker.register(waker);
    }

    /// Transfer the oldest queued command to its execution owner without waiting.
    pub fn pop(&self) -> Option<Command<W, V, B, S>> {
        let entry = lock(&self.state).queue.pop_front();
        entry.map(|(_, command)| command)
    }

    /// Whether accepted work remains queued rather than executing.
    pub fn has_queued(&self) -> bool {
        !lock(&self.state).queue.is_empty()
    }

    /// Mark queued replies abandoned without releasing commands or their capacity.
    /// Delivery may end immediately, but completion-only polling still waits for
    /// actual completion (reported as `Canceled`) or producer loss (`Unavailable`).
    pub fn abandon_queued(&self) {
        let replies: Vec<_> = lock(&self.state)
            .queue
            .iter()
            .map(|(_, command)| {
                command.reply.abandoned.store(true, Ordering::Release);
                command.reply.clone()
            })
            .collect();
        for reply in replies {
            let waker = lock(&reply.state).waker.take();
            if let Some(waker) = waker {
                waker.wake();
            }
        }
    }

    /// Compute a minimum over a scope snapshot, invoking caller policy outside locks.
    pub fn queued_min<T: Ord>(&self, key: impl Fn(&S) -> T) -> Option<T> {
        let scopes: Vec<_> = lock(&self.state)
            .queue
            .iter()
            .map(|(scope, _)| scope.clone())
            .collect();
        scopes.iter().map(|scope| key(scope)).min()
    }

    /// Remove unstarted commands for caller-defined failure completion or process
    /// loss. Drop outside the lock: permits release against the same mailbox.
    pub fn take_queued(&self) -> VecDeque<Command<W, V, B, S>> {
        let queue = std::mem::take(&mut lock(&self.state).queue);
        queue.into_iter().map(|(_, command)| command).collect()
    }
}

impl<W, V, B, S: Scope> Receipt<W, V, B, S> {
    /// Wait for the accepted work's fence, ignoring cancellation as an early
    /// return condition. The caller must check its scope after completion.
    /// `Canceled` means actual completion arrived but abandoned delivery discarded
    /// its output, not merely that cancellation or abandonment was requested.
    /// Producer loss returns `Unavailable`, not a successful ownership fence.
    /// Producers must retain `Command::permit` until external resources are safe.
    /// Values are consumed once; polling again after a value returns `Pending`,
    /// not `Canceled`. Discarded and producer-loss errors remain observable.
    pub fn poll_completion(&self, cx: &mut Context<'_>) -> Poll<Result<Completion<V, B>>> {
        self.reply.poll_completion(cx)
    }
}

impl<W, V, B, S: Scope> Future for Receipt<W, V, B, S> {
    /// Delivery observes caller policy separately from accepted-work ownership.
    type Output = Result<Completion<V, B>, S::Error>;

    /// Register cancellation before checking policy and the one-shot reply.
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if let Some(cancellation) = &self.cancellation {
            cancellation.register(cx.waker());
        }
        if let Err(error) = self.scope.check() {
            return Poll::Ready(Err(error));
        }
        if self.reply.is_abandoned() {
            return Poll::Ready(Err(Error::Canceled.into()));
        }
        let result = self.reply.poll_completion(cx);
        // Abandonment may precede waker registration after the first check.
        if result.is_pending() && self.reply.is_abandoned() {
            return Poll::Ready(Err(Error::Canceled.into()));
        }
        result.map(|result| result.map_err(Into::into))
    }
}

impl<W, V, B, S: Scope> Drop for Receipt<W, V, B, S> {
    /// Abandon delivery and discard unread output without fencing producer work.
    /// Notify the owner only while it can still observe the abandonment. A
    /// completed reply needs no owner turn: its executor already has the result.
    fn drop(&mut self) {
        self.reply.abandoned.store(true, Ordering::Release);
        let (completion, pending) = {
            let mut state = lock(&self.reply.state);
            (
                state.completion.take(),
                state.status == ReplyStatus::Pending,
            )
        };
        drop(completion);
        if pending {
            self.permit.credits.waker.wake();
        }
    }
}

impl<V, B> Reply<V, B> {
    /// Create a reply that accepts at most one completion for this generation.
    pub fn new(generation: u64) -> Self {
        Self {
            generation,
            abandoned: AtomicBool::new(false),
            state: Mutex::new(ReplyState {
                completion: None,
                waker: None,
                status: ReplyStatus::Pending,
            }),
        }
    }

    /// Whether the consumer abandoned delivery, without canceling accepted work.
    pub fn is_abandoned(&self) -> bool {
        self.abandoned.load(Ordering::Acquire)
    }

    /// Finish this generation once, discarding abandoned results outside the lock.
    pub fn complete(
        &self,
        generation: u64,
        completion: Completion<V, B>,
    ) -> Result<(), StaleCompletion> {
        let mut state = lock(&self.state);
        if generation != self.generation || state.status != ReplyStatus::Pending {
            return Err(StaleCompletion);
        }
        let discarded = if !self.is_abandoned() {
            state.status = ReplyStatus::Completed;
            state.completion = Some(completion);
            None
        } else {
            state.status = ReplyStatus::Discarded;
            Some(completion)
        };
        let waker = state.waker.take();
        drop(state);
        drop(discarded);
        if let Some(waker) = waker {
            waker.wake();
        }
        Ok(())
    }

    /// Consume a result or register the sole delivery waiter, ignoring cancellation.
    fn poll_completion(&self, cx: &mut Context<'_>) -> Poll<Result<Completion<V, B>>> {
        let waker = cx.waker().clone();
        let mut state = lock(&self.state);
        if let Some(completion) = state.completion.take() {
            return Poll::Ready(Ok(completion));
        }
        if state.status == ReplyStatus::Lost {
            return Poll::Ready(Err(Error::Unavailable));
        }
        if state.status == ReplyStatus::Discarded {
            return Poll::Ready(Err(Error::Canceled));
        }
        let old = state.waker.replace(waker);
        drop(state);
        drop(old);
        Poll::Pending
    }
}

impl<V, B> Drop for Producer<V, B> {
    /// Publish producer loss and return credit only if completion never arrived.
    fn drop(&mut self) {
        let mut state = lock(&self.reply.state);
        if state.status != ReplyStatus::Pending {
            return;
        }
        state.status = ReplyStatus::Lost;
        let waker = state.waker.take();
        drop(state);
        self.credit.release();
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

/// Independently snapshottable scope paired with its uniquely owned command.
type Queued<W, V, B, S> = (Arc<S>, Command<W, V, B, S>);

/// Admission lifecycle and unstarted work, protected by one queue lock.
struct State<W, V, B, S: Scope> {
    admission: Admission,

    queue: VecDeque<Queued<W, V, B, S>>,
}

/// Admission only moves forward; closing never permits installation again.
#[derive(Clone, Copy, Eq, PartialEq)]
enum Admission {
    /// No driver has installed this mailbox yet.
    Uninstalled,
    /// The installed driver accepts work within the shared capacity limit.
    Open,
    /// Admission stopped permanently, independently of retained work and receipts.
    Closed,
}

/// Mutually exclusive lifecycle outcomes; producer loss is not successful fencing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ReplyStatus {
    /// An execution owner may still publish the first completion.
    Pending,
    /// Completion arrived with output, which may already have been consumed.
    Completed,
    /// Completion arrived but abandoned delivery discarded its output.
    Discarded,
    /// The last execution owner disappeared before publishing completion.
    Lost,
}

/// Result and waiter state, always detached before invoking caller code.
struct ReplyState<V, B> {
    completion: Option<Completion<V, B>>,

    waker: Option<Waker>,

    status: ReplyStatus,
}

/// Capacity accounting that does not keep the mailbox itself alive. The drain
/// flag enables release notifications only once a driver can wait for them.
struct Credits {
    outstanding: AtomicUsize,

    draining: AtomicBool,

    waker: AtomicWaker,
}

/// Both the accepted command and its receipt retain this permit. Dropping a
/// receipt cannot release capacity while accepted work still owns resources.
struct Permit {
    credits: Arc<Credits>,

    released: AtomicBool,
}

impl Permit {
    /// Release capacity at most once, waking the mailbox driver only when a
    /// drain may be waiting for the final return. Submitters never wait for
    /// capacity, so an open mailbox has no release waiter to notify.
    fn release(&self) {
        if !self.released.swap(true, Ordering::AcqRel) {
            // Pair the decrement with stop_admission using SeqCst. On a weakly
            // ordered CPU, either the drainer sees zero outstanding or this
            // release sees draining, so the final release cannot miss a wake.
            self.credits.outstanding.fetch_sub(1, Ordering::SeqCst);
            if self.credits.draining.load(Ordering::SeqCst) {
                self.credits.waker.wake();
            }
        }
    }
}

impl Drop for Permit {
    /// Return retained capacity when the last shared owner disappears.
    fn drop(&mut self) {
        self.release();
    }
}

/// Recover poisoned state without running user callbacks or destructors under lock.
/// Mutations preserve ownership invariants even if caller code later panics.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// Pure ownership, admission, wake-ordering, and reentrant disposal regressions.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{cancel::Cancellation, xthread::tests::WakeCounter};
    use std::sync::atomic::AtomicUsize;

    /// Producer loss is terminal even when a surviving reply receives a late result.
    #[test]
    fn late_completion_after_producer_loss_is_rejected_and_dropped_once() {
        let (mailbox, scope) = setup();
        let receipt = mailbox.submit(7, String::new(), &scope, None).unwrap();
        let command = mailbox.pop().unwrap();
        let reply = command.reply.clone();
        drop(command);
        assert_eq!(mailbox.outstanding(), 0);
        let dropped = Arc::new(AtomicUsize::new(0));
        assert_eq!(
            reply.complete(
                7,
                Completion {
                    value: 42,
                    budget: Some(Tracked(dropped.clone())),
                }
            ),
            Err(StaleCompletion)
        );
        assert_eq!(dropped.load(Ordering::Relaxed), 1);
        assert!(matches!(
            receipt.poll_completion(&mut Context::from_waker(Waker::noop())),
            Poll::Ready(Err(Error::Unavailable))
        ));
        drop(receipt);
        assert_eq!(mailbox.outstanding(), 0);
    }

    /// Cancellation-only policy for exercising receipt and producer ownership.
    #[derive(Clone)]
    struct TestScope(Cancellation);

    impl Scope for TestScope {
        /// Mailbox fixtures use portable runtime failure classifications.
        type Error = Error;

        /// Admit work only while its shared cancellation scope remains active.
        fn check(&self) -> Result<()> {
            if self.0.is_canceled() {
                Err(Error::Canceled)
            } else {
                Ok(())
            }
        }

        /// Supply the shared cancellation source for receipt wake registration.
        fn cancel_token(&self) -> Option<&crate::CancelToken> {
            Some(self.0.token())
        }
    }

    /// Counts destruction of the application budget retained by a command.
    struct Tracked(Arc<AtomicUsize>);

    impl Drop for Tracked {
        /// Record release of the application budget independently of mailbox credit.
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// One-command fixture carrying owned text and a tracked budget.
    type TestMailbox = Mailbox<String, usize, Tracked, TestScope>;

    /// Install a fresh one-slot mailbox with an uncanceled scope.
    fn setup() -> (Arc<TestMailbox>, TestScope) {
        let mailbox = Arc::new(TestMailbox::new(1).unwrap());
        mailbox.install().unwrap();
        (mailbox, TestScope(Cancellation::new().unwrap()))
    }

    /// Canceling and dropping delivery retains accepted work and application capacity.
    #[test]
    fn cancellation_and_detachment_do_not_release_accepted_ownership() {
        let (mailbox, scope) = setup();
        let dropped = Arc::new(AtomicUsize::new(0));
        let mut receipt = mailbox
            .submit(1, "owned".into(), &scope, Some(Tracked(dropped.clone())))
            .unwrap();
        let mut command = mailbox.pop().unwrap();
        let count = Arc::new(WakeCounter::default());
        let waker = Waker::from(count.clone());
        let mut cx = Context::from_waker(&waker);
        mailbox.register(&waker);
        assert!(Pin::new(&mut receipt).poll(&mut cx).is_pending());
        scope.0.cancel().unwrap();
        assert!(count.count() > 0);
        assert!(matches!(
            Pin::new(&mut receipt).poll(&mut cx),
            Poll::Ready(Err(Error::Canceled))
        ));
        assert!(receipt.poll_completion(&mut cx).is_pending());
        drop(receipt);
        assert!(command.reply.is_abandoned());
        assert_eq!(mailbox.outstanding(), 1);
        assert_eq!(dropped.load(Ordering::Relaxed), 0);
        let fresh = TestScope(Cancellation::new().unwrap());
        assert!(matches!(
            mailbox.submit(2, String::new(), &fresh, None),
            Err(Error::Overloaded)
        ));
        command
            .reply
            .complete(
                command.generation,
                Completion {
                    value: 9,
                    budget: command.budget.take(),
                },
            )
            .unwrap();
        assert!(command.reply.state.lock().unwrap().completion.is_none());
        assert_eq!(dropped.load(Ordering::Relaxed), 1);
        assert_eq!(mailbox.outstanding(), 1);
        drop(command);
        assert_eq!(mailbox.outstanding(), 0);
    }

    /// Abandonment wakes delivery outside locks without fencing accepted ownership.
    #[test]
    fn abandoning_pending_delivery_wakes_without_releasing_ownership() {
        let (mailbox, scope) = setup();
        let dropped = Arc::new(AtomicUsize::new(0));
        let mut receipt = mailbox
            .submit(7, String::new(), &scope, Some(Tracked(dropped.clone())))
            .unwrap();

        /// Reenter both locks from wake to verify notification is detached.
        struct Reenter {
            mailbox: Arc<TestMailbox>,

            reply: Arc<Reply<usize, Tracked>>,

            wakes: AtomicUsize,
        }

        impl std::task::Wake for Reenter {
            /// Inspect queued ownership and the reply during notification.
            fn wake(self: Arc<Self>) {
                assert!(self.mailbox.state.try_lock().is_ok());
                assert!(self.reply.state.try_lock().is_ok());
                assert_eq!(self.mailbox.outstanding(), 1);
                self.wakes.fetch_add(1, Ordering::Relaxed);
            }
        }
        let counter = Arc::new(Reenter {
            mailbox: mailbox.clone(),
            reply: receipt.reply.clone(),
            wakes: AtomicUsize::new(0),
        });
        let waker = Waker::from(counter.clone());
        let mut cx = Context::from_waker(&waker);
        assert!(Pin::new(&mut receipt).poll(&mut cx).is_pending());
        mailbox.abandon_queued();
        assert_eq!(counter.wakes.load(Ordering::Relaxed), 1);
        assert!(matches!(
            Pin::new(&mut receipt).poll(&mut cx),
            Poll::Ready(Err(Error::Canceled))
        ));
        assert!(mailbox.has_queued());
        assert_eq!(mailbox.outstanding(), 1);
        assert_eq!(dropped.load(Ordering::Relaxed), 0);
        let mut fence_cx = Context::from_waker(Waker::noop());
        assert!(receipt.poll_completion(&mut fence_cx).is_pending());
        let mut command = mailbox.pop().unwrap();
        command
            .reply
            .complete(
                7,
                Completion {
                    value: 42,
                    budget: command.budget.take(),
                },
            )
            .unwrap();
        assert!(matches!(
            receipt.poll_completion(&mut fence_cx),
            Poll::Ready(Err(Error::Canceled))
        ));
        assert_eq!(dropped.load(Ordering::Relaxed), 1);
        drop(command);
        assert_eq!(mailbox.outstanding(), 1);
        drop(receipt);
        assert_eq!(mailbox.outstanding(), 0);
    }

    /// Dropping a completed receipt must not request another owner turn.
    #[test]
    fn completed_receipt_drop_does_not_wake_the_driver() {
        for poll_first in [false, true] {
            let (mailbox, scope) = setup();
            let receipt = mailbox.submit(1, String::new(), &scope, None).unwrap();
            let command = mailbox.pop().unwrap();
            command
                .reply
                .complete(
                    command.generation,
                    Completion {
                        value: 7,
                        budget: None,
                    },
                )
                .unwrap();
            let count = Arc::new(WakeCounter::default());
            let waker = Waker::from(count.clone());
            if poll_first {
                let mut cx = Context::from_waker(&waker);
                assert!(matches!(
                    receipt.poll_completion(&mut cx),
                    Poll::Ready(Ok(_))
                ));
            }
            mailbox.register(&waker);
            drop(receipt);
            assert_eq!(count.count(), 0, "completed reply has no owner work left");
            drop(command);
            assert_eq!(mailbox.outstanding(), 0);
            assert_eq!(count.count(), 0, "final permit release needs no wake");
        }
    }

    /// Disposing the producer before a completed receipt leaves the receipt with
    /// the last permit, whose release must not wake an open driver.
    #[test]
    fn completed_command_disposed_producer_first_does_not_wake_the_driver() {
        let (mailbox, scope) = setup();
        let receipt = mailbox.submit(1, String::new(), &scope, None).unwrap();
        let command = mailbox.pop().unwrap();
        command
            .reply
            .complete(
                command.generation,
                Completion {
                    value: 7,
                    budget: None,
                },
            )
            .unwrap();
        let count = Arc::new(WakeCounter::default());
        let waker = Waker::from(count.clone());
        mailbox.register(&waker);
        drop(command);
        assert_eq!(mailbox.outstanding(), 1);
        assert_eq!(count.count(), 0);
        drop(receipt);
        assert_eq!(mailbox.outstanding(), 0);
        assert_eq!(count.count(), 0, "open mailbox has no capacity waiter");
    }

    /// Disposing the receipt before a completed producer also releases the final
    /// permit without waking an open driver.
    #[test]
    fn completed_command_disposed_receipt_first_does_not_wake_the_driver() {
        let (mailbox, scope) = setup();
        let receipt = mailbox.submit(1, String::new(), &scope, None).unwrap();
        let command = mailbox.pop().unwrap();
        command
            .reply
            .complete(
                command.generation,
                Completion {
                    value: 7,
                    budget: None,
                },
            )
            .unwrap();
        let count = Arc::new(WakeCounter::default());
        let waker = Waker::from(count.clone());
        mailbox.register(&waker);
        drop(receipt);
        assert_eq!(mailbox.outstanding(), 1);
        assert_eq!(count.count(), 0);
        drop(command);
        assert_eq!(mailbox.outstanding(), 0);
        assert_eq!(count.count(), 0, "open mailbox has no capacity waiter");
    }

    /// Closing admission restores release notifications so a drain polled after
    /// either disposal ordering observes the final return.
    #[test]
    fn draining_command_disposal_wakes_the_driver_on_final_release() {
        for producer_first in [false, true] {
            let (mailbox, scope) = setup();
            let receipt = mailbox.submit(1, String::new(), &scope, None).unwrap();
            let command = mailbox.pop().unwrap();
            command
                .reply
                .complete(
                    command.generation,
                    Completion {
                        value: 7,
                        budget: None,
                    },
                )
                .unwrap();
            let count = Arc::new(WakeCounter::default());
            let waker = Waker::from(count.clone());
            mailbox.register(&waker);
            mailbox.stop_admission();
            assert_eq!(count.count(), 0, "closing admission needs no wake");
            if producer_first {
                drop(command);
                assert_eq!(mailbox.outstanding(), 1);
                assert_eq!(count.count(), 0);
                drop(receipt);
            } else {
                drop(receipt);
                assert_eq!(mailbox.outstanding(), 1);
                assert_eq!(count.count(), 0);
                drop(command);
            }
            assert_eq!(mailbox.outstanding(), 0);
            assert_eq!(count.count(), 1, "final release must wake the drainer");
        }
    }

    /// Dropping an uncompleted receipt still tells the owner to abandon its work.
    #[test]
    fn pending_receipt_drop_wakes_the_driver() {
        let (mailbox, scope) = setup();
        let receipt = mailbox.submit(1, String::new(), &scope, None).unwrap();
        let count = Arc::new(WakeCounter::default());
        let waker = Waker::from(count.clone());
        mailbox.register(&waker);
        drop(receipt);
        assert_eq!(count.count(), 1);
        assert_eq!(mailbox.outstanding(), 1);
        let command = mailbox.pop().unwrap();
        assert!(command.reply.is_abandoned());
        drop(command);
        assert_eq!(mailbox.outstanding(), 0);
    }

    /// Either deterministic completion/abandonment order remains observable
    /// without missing an owner wake for work that is still unfinished.
    #[test]
    fn completion_and_abandonment_orderings_never_miss_a_needed_wake() {
        for completion_first in [false, true] {
            let (mailbox, scope) = setup();
            let receipt = mailbox.submit(1, String::new(), &scope, None).unwrap();
            let command = mailbox.pop().unwrap();
            let count = Arc::new(WakeCounter::default());
            let waker = Waker::from(count.clone());
            mailbox.register(&waker);
            if completion_first {
                command
                    .reply
                    .complete(
                        command.generation,
                        Completion {
                            value: 7,
                            budget: None,
                        },
                    )
                    .unwrap();
                assert_eq!(count.count(), 0);
                drop(receipt);
                assert_eq!(count.count(), 0, "abandonment followed completion");
            } else {
                drop(receipt);
                assert_eq!(count.count(), 1, "abandonment preceded completion");
                command
                    .reply
                    .complete(
                        command.generation,
                        Completion {
                            value: 7,
                            budget: None,
                        },
                    )
                    .unwrap();
                assert_eq!(count.count(), 1, "discarded output needs no extra wake");
                assert!(command.reply.is_abandoned());
            }
            drop(command);
            assert_eq!(mailbox.outstanding(), 0);
        }
    }

    /// Abandonment during registration cannot strand a delivery waiter.
    #[test]
    fn abandonment_during_waker_registration_returns_cancellation() {
        use std::task::{RawWaker, RawWakerVTable};
        thread_local! {
            static MAILBOX: std::cell::RefCell<Option<Arc<TestMailbox>>> = const { std::cell::RefCell::new(None) };
        }

        /// Inject abandonment between the initial check and reply registration.
        unsafe fn clone_raw(_: *const ()) -> RawWaker {
            MAILBOX.with(|slot| {
                if let Some(mailbox) = slot.borrow_mut().take() {
                    mailbox.abandon_queued();
                }
            });
            RawWaker::new(std::ptr::null(), &VTABLE)
        }

        /// No payload is owned by this stateless waker.
        unsafe fn noop(_: *const ()) {}

        static VTABLE: RawWakerVTable = RawWakerVTable::new(clone_raw, noop, noop, noop);
        let (mailbox, scope) = setup();
        let mut receipt = mailbox.submit(7, String::new(), &scope, None).unwrap();
        // Isolate reply registration from the separate scope-cancellation waker.
        receipt.cancellation = None;
        MAILBOX.with(|slot| *slot.borrow_mut() = Some(mailbox.clone()));
        // SAFETY: callbacks own no pointer and only access thread-local test state.
        let waker = unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) };
        assert!(matches!(
            Pin::new(&mut receipt).poll(&mut Context::from_waker(&waker)),
            Poll::Ready(Err(Error::Canceled))
        ));
        assert_eq!(mailbox.outstanding(), 1);
        drop(mailbox.take_queued());
        assert_eq!(mailbox.outstanding(), 0);
    }

    /// Abandonment is not a fence; discarded completion wakes and retains owner credit.
    #[test]
    fn abandoned_queued_completion_is_terminal_only_after_completion() {
        for poll_before_complete in [false, true] {
            for receipt_dropped_first in [false, true] {
                let mailbox = Arc::new(Mailbox::<(), Tracked, Tracked, TestScope>::new(1).unwrap());
                mailbox.install().unwrap();
                let scope = TestScope(Cancellation::new().unwrap());
                let values = Arc::new(AtomicUsize::new(0));
                let budgets = Arc::new(AtomicUsize::new(0));
                let mut receipt = mailbox
                    .submit(7, (), &scope, Some(Tracked(budgets.clone())))
                    .unwrap();
                mailbox.abandon_queued();
                let count = Arc::new(WakeCounter::default());
                let waker = Waker::from(count.clone());
                let mut cx = Context::from_waker(&waker);
                assert!(matches!(
                    Pin::new(&mut receipt).poll(&mut cx),
                    Poll::Ready(Err(Error::Canceled))
                ));
                if poll_before_complete {
                    assert!(receipt.poll_completion(&mut cx).is_pending());
                }
                let mut command = mailbox.pop().unwrap();
                assert!(command.reply.is_abandoned());
                assert_eq!(mailbox.outstanding(), 1);
                assert_eq!(budgets.load(Ordering::Relaxed), 0);
                assert_eq!(count.count(), 0);
                command
                    .reply
                    .complete(
                        7,
                        Completion {
                            value: Tracked(values.clone()),
                            budget: command.budget.take(),
                        },
                    )
                    .unwrap();
                assert_eq!(count.count(), usize::from(poll_before_complete));
                assert_eq!(values.load(Ordering::Relaxed), 1);
                assert_eq!(budgets.load(Ordering::Relaxed), 1);
                for _ in 0..2 {
                    assert!(matches!(
                        receipt.poll_completion(&mut cx),
                        Poll::Ready(Err(Error::Canceled))
                    ));
                }
                assert_eq!(
                    command.reply.complete(
                        7,
                        Completion {
                            value: Tracked(values.clone()),
                            budget: Some(Tracked(budgets.clone())),
                        },
                    ),
                    Err(StaleCompletion)
                );
                assert_eq!(values.load(Ordering::Relaxed), 2);
                assert_eq!(budgets.load(Ordering::Relaxed), 2);
                assert_eq!(mailbox.outstanding(), 1);
                assert!(matches!(
                    mailbox.submit(8, (), &scope, None),
                    Err(Error::Overloaded)
                ));
                if receipt_dropped_first {
                    drop(receipt);
                    assert_eq!(mailbox.outstanding(), 1);
                    drop(command);
                } else {
                    drop(command);
                    assert_eq!(mailbox.outstanding(), 1);
                    assert!(matches!(
                        receipt.poll_completion(&mut cx),
                        Poll::Ready(Err(Error::Canceled))
                    ));
                    drop(receipt);
                }
                assert_eq!(mailbox.outstanding(), 0);
                assert_eq!(values.load(Ordering::Relaxed), 2);
                assert_eq!(budgets.load(Ordering::Relaxed), 2);
            }
        }
    }

    /// Stale results cannot fence abandoned work; last producer loss remains distinct.
    #[test]
    fn abandoned_queued_stale_completion_waits_for_last_producer_loss() {
        let (mailbox, scope) = setup();
        let dropped = Arc::new(AtomicUsize::new(0));
        let receipt = mailbox
            .submit(7, String::new(), &scope, Some(Tracked(dropped.clone())))
            .unwrap();
        mailbox.abandon_queued();
        let count = Arc::new(WakeCounter::default());
        let waker = Waker::from(count.clone());
        let mut cx = Context::from_waker(&waker);
        assert!(receipt.poll_completion(&mut cx).is_pending());
        let command = mailbox.pop().unwrap();
        let reply = command.reply.clone();
        let producer = command.permit.clone();
        assert_eq!(
            reply.complete(
                8,
                Completion {
                    value: 0,
                    budget: Some(Tracked(dropped.clone())),
                },
            ),
            Err(StaleCompletion)
        );
        assert_eq!(dropped.load(Ordering::Relaxed), 1);
        assert!(receipt.poll_completion(&mut cx).is_pending());
        assert_eq!(count.count(), 0);
        assert_eq!(mailbox.outstanding(), 1);
        drop(command);
        assert_eq!(dropped.load(Ordering::Relaxed), 2);
        assert!(receipt.poll_completion(&mut cx).is_pending());
        assert_eq!(count.count(), 0);
        assert_eq!(mailbox.outstanding(), 1);
        drop(producer);
        assert_eq!(count.count(), 1);
        assert_eq!(mailbox.outstanding(), 0);
        assert!(matches!(
            receipt.poll_completion(&mut cx),
            Poll::Ready(Err(Error::Unavailable))
        ));
        assert_eq!(
            reply.complete(
                7,
                Completion {
                    value: 1,
                    budget: Some(Tracked(dropped.clone())),
                },
            ),
            Err(StaleCompletion)
        );
        assert_eq!(dropped.load(Ordering::Relaxed), 3);
        assert!(matches!(
            receipt.poll_completion(&mut cx),
            Poll::Ready(Err(Error::Unavailable))
        ));
        drop(receipt);
        assert_eq!(mailbox.outstanding(), 0);
    }

    /// Generation checks and one-shot completion preserve the first owned result.
    #[test]
    fn stale_and_duplicate_completions_cannot_replace_owned_result() {
        let (mailbox, scope) = setup();
        let dropped = Arc::new(AtomicUsize::new(0));
        let mut receipt = mailbox
            .submit(17, "work".into(), &scope, Some(Tracked(dropped.clone())))
            .unwrap();
        let mut command = mailbox.pop().unwrap();
        assert_eq!(command.work, "work");
        assert_eq!(
            command.reply.complete(
                18,
                Completion {
                    value: 0,
                    budget: None
                }
            ),
            Err(StaleCompletion)
        );
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert!(Pin::new(&mut receipt).poll(&mut cx).is_pending());
        command
            .reply
            .complete(
                17,
                Completion {
                    value: 42,
                    budget: command.budget.take(),
                },
            )
            .unwrap();
        assert_eq!(
            command.reply.complete(
                17,
                Completion {
                    value: 0,
                    budget: None
                }
            ),
            Err(StaleCompletion)
        );
        drop(command);
        assert_eq!(mailbox.outstanding(), 1);
        assert!(matches!(
            mailbox.submit(19, String::new(), &scope, None),
            Err(Error::Overloaded)
        ));
        let Poll::Ready(Ok(completion)) = Pin::new(&mut receipt).poll(&mut cx) else {
            panic!("missing completion")
        };
        assert_eq!(completion.value, 42);
        assert!(completion.budget.is_some());
        assert_eq!(dropped.load(Ordering::Relaxed), 0);
        // A consumed normal value is not a discarded completion or producer loss.
        assert!(receipt.poll_completion(&mut cx).is_pending());
        assert!(Pin::new(&mut receipt).poll(&mut cx).is_pending());
        drop(receipt);
        assert_eq!(mailbox.outstanding(), 0);
        drop(completion);
        assert_eq!(dropped.load(Ordering::Relaxed), 1);
    }

    /// Completion-only polling ignores cancellation, and unread output releases on drop.
    #[test]
    fn completion_only_poll_fences_cancel_and_unread_drop_reclaims_budget() {
        let (mailbox, scope) = setup();
        let dropped = Arc::new(AtomicUsize::new(0));
        let receipt = mailbox
            .submit(1, String::new(), &scope, Some(Tracked(dropped.clone())))
            .unwrap();
        let mut command = mailbox.pop().unwrap();
        scope.0.cancel().unwrap();
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert!(receipt.poll_completion(&mut cx).is_pending());
        command
            .reply
            .complete(
                1,
                Completion {
                    value: 7,
                    budget: command.budget.take(),
                },
            )
            .unwrap();
        let Poll::Ready(Ok(completion)) = receipt.poll_completion(&mut cx) else {
            panic!("missing fence")
        };
        assert_eq!(completion.value, 7);
        drop((command, receipt, completion));
        assert_eq!(dropped.load(Ordering::Relaxed), 1);
        assert_eq!(mailbox.outstanding(), 0);

        let scope = TestScope(Cancellation::new().unwrap());
        let receipt = mailbox
            .submit(2, String::new(), &scope, Some(Tracked(dropped.clone())))
            .unwrap();
        let mut command = mailbox.pop().unwrap();
        command
            .reply
            .complete(
                2,
                Completion {
                    value: 8,
                    budget: command.budget.take(),
                },
            )
            .unwrap();
        drop(command);
        assert_eq!(dropped.load(Ordering::Relaxed), 1);
        drop(receipt);
        assert_eq!(dropped.load(Ordering::Relaxed), 2);
        assert_eq!(mailbox.outstanding(), 0);
    }

    #[test]
    fn canceled_completion_poll_waits_for_reply_not_cancellation() {
        let (mailbox, scope) = setup();
        let receipt = mailbox.submit(1, String::new(), &scope, None).unwrap();
        let command = mailbox.pop().unwrap();
        scope.0.cancel().unwrap();
        let counter = Arc::new(WakeCounter::default());
        let waker = Waker::from(counter.clone());
        let mut cx = Context::from_waker(&waker);
        assert!(receipt.poll_completion(&mut cx).is_pending());
        assert_eq!(counter.count(), 0);
        assert!(receipt.poll_completion(&mut cx).is_pending());
        assert_eq!(counter.count(), 0);
        drop(command);
        assert_eq!(counter.count(), 1);
        assert!(matches!(
            receipt.poll_completion(&mut cx),
            Poll::Ready(Err(Error::Unavailable))
        ));
    }

    /// Closing admission retains accepted ownership until queued producers are disposed.
    #[test]
    fn admission_close_and_queue_drop_retain_receipt_capacity() {
        assert!(matches!(
            TestMailbox::new(0),
            Err(Error::InvalidConfiguration)
        ));
        let mailbox = Arc::new(TestMailbox::new(1).unwrap());
        let scope = TestScope(Cancellation::new().unwrap());
        assert!(matches!(
            mailbox.submit(1, String::new(), &scope, None),
            Err(Error::Unavailable)
        ));
        mailbox.install().unwrap();
        assert_eq!(mailbox.install(), Err(Error::InvalidConfiguration));
        let mut receipt = mailbox.submit(2, String::new(), &scope, None).unwrap();
        assert!(mailbox.has_queued());
        assert_eq!(mailbox.queued_min(|_| 5), Some(5));
        mailbox.stop_admission();
        mailbox.abandon_queued();
        assert_eq!(mailbox.uninstall(), Err(Error::Unavailable));
        assert!(matches!(
            mailbox.submit(3, String::new(), &scope, None),
            Err(Error::Unavailable)
        ));
        drop(mailbox.take_queued());
        assert!(!mailbox.has_queued());
        assert_eq!(mailbox.outstanding(), 0);
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert!(matches!(
            Pin::new(&mut receipt).poll(&mut cx),
            Poll::Ready(Err(Error::Canceled))
        ));
        drop(receipt);
        mailbox.uninstall().unwrap();
        assert_eq!(mailbox.install(), Err(Error::InvalidConfiguration));
    }

    /// Closing an uninstalled or idle mailbox is permanent, even after successful detach.
    #[test]
    fn admission_never_reopens_after_close_or_uninstall() {
        let scope = TestScope(Cancellation::new().unwrap());
        for install_first in [false, true] {
            for stop_first in [false, true] {
                let mailbox = Arc::new(TestMailbox::new(1).unwrap());
                if install_first {
                    mailbox.install().unwrap();
                }
                if stop_first {
                    mailbox.stop_admission();
                }
                mailbox.uninstall().unwrap();
                mailbox.uninstall().unwrap();
                assert_eq!(mailbox.install(), Err(Error::InvalidConfiguration));
                assert!(matches!(
                    mailbox.submit(1, String::new(), &scope, None),
                    Err(Error::Unavailable)
                ));
                assert_eq!(mailbox.outstanding(), 0);
            }
        }
    }

    /// Work and completion notifications cover registration before and after readiness.
    #[test]
    fn cross_thread_notifications_cover_registration_orders() {
        for submit_first in [false, true] {
            for complete_first in [false, true] {
                let (mailbox, scope) = setup();
                let count = Arc::new(WakeCounter::default());
                let waker = Waker::from(count.clone());
                let mut cx = Context::from_waker(&waker);
                if !submit_first {
                    mailbox.register(&waker);
                }
                let sender = mailbox.clone();
                let mut receipt = std::thread::spawn(move || {
                    sender.submit(1, String::new(), &scope, None).unwrap()
                })
                .join()
                .unwrap();
                assert_eq!(count.count(), usize::from(!submit_first));
                mailbox.register(&waker);
                assert!(mailbox.has_queued());
                if !complete_first {
                    assert!(Pin::new(&mut receipt).poll(&mut cx).is_pending());
                }
                let command = mailbox.pop().unwrap();
                command
                    .reply
                    .complete(
                        1,
                        Completion {
                            value: 1,
                            budget: None,
                        },
                    )
                    .unwrap();
                assert_eq!(
                    count.count(),
                    usize::from(!submit_first) + usize::from(!complete_first)
                );
                assert!(matches!(
                    Pin::new(&mut receipt).poll(&mut cx),
                    Poll::Ready(Ok(_))
                ));
                drop((command, receipt));
                assert_eq!(mailbox.outstanding(), 0);
            }
        }
    }

    /// Producer loss wakes both receipt paths and returns admission without a false fence.
    #[test]
    fn producer_loss_wakes_both_wait_paths_and_releases_credit() {
        let (mailbox, scope) = setup();
        let mut receipt = mailbox.submit(1, String::new(), &scope, None).unwrap();
        let count = Arc::new(WakeCounter::default());
        let waker = Waker::from(count.clone());
        let mut cx = Context::from_waker(&waker);
        assert!(receipt.poll_completion(&mut cx).is_pending());
        let command = mailbox.pop().unwrap();
        std::thread::spawn(move || drop(command)).join().unwrap();
        assert_eq!(count.count(), 1);
        assert!(matches!(
            receipt.poll_completion(&mut cx),
            Poll::Ready(Err(Error::Unavailable))
        ));
        assert!(matches!(
            Pin::new(&mut receipt).poll(&mut cx),
            Poll::Ready(Err(Error::Unavailable))
        ));
        assert_eq!(mailbox.outstanding(), 0);
        assert!(mailbox.submit(2, String::new(), &scope, None).is_ok());
    }

    /// Accepted commands retain credit without creating a cycle back to the mailbox.
    #[test]
    fn queued_owners_do_not_keep_mailbox_alive() {
        let (mailbox, scope) = setup();
        let weak = Arc::downgrade(&mailbox);
        let dropped = Arc::new(AtomicUsize::new(0));
        let receipt = mailbox
            .submit(1, String::new(), &scope, Some(Tracked(dropped.clone())))
            .unwrap();
        drop(mailbox);
        assert!(weak.upgrade().is_none());
        assert_eq!(dropped.load(Ordering::Relaxed), 1);
        assert!(matches!(
            receipt.poll_completion(&mut Context::from_waker(futures::task::noop_waker_ref())),
            Poll::Ready(Err(Error::Unavailable))
        ));
    }

    /// Discarding abandoned output permits its destructor to reenter the completed reply.
    #[test]
    fn abandoned_completion_destructor_can_reenter_reply() {
        /// Checks terminal reply state during application budget destruction.
        struct Reenter(std::sync::Weak<Reply<(), Reenter>>);

        impl Drop for Reenter {
            /// Reenter the reply lock after completion has detached discarded output.
            fn drop(&mut self) {
                let reply = self.0.upgrade().unwrap();
                assert_eq!(lock(&reply.state).status, ReplyStatus::Discarded);
            }
        }
        let reply = Arc::new(Reply::new(1));
        reply.abandoned.store(true, Ordering::Release);
        reply
            .complete(
                1,
                Completion {
                    value: (),
                    budget: Some(Reenter(Arc::downgrade(&reply))),
                },
            )
            .unwrap();
        assert!(lock(&reply.state).completion.is_none());
    }

    /// Cloned execution owners retain both loss notification and capacity until last drop.
    #[test]
    fn producer_clones_retain_loss_notification_until_last_owner() {
        let (mailbox, scope) = setup();
        let receipt = mailbox.submit(1, String::new(), &scope, None).unwrap();
        let command = mailbox.pop().unwrap();
        let producer = command.permit.clone();
        drop(command);
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert!(receipt.poll_completion(&mut cx).is_pending());
        assert_eq!(mailbox.outstanding(), 1);
        drop(producer);
        assert!(matches!(
            receipt.poll_completion(&mut cx),
            Poll::Ready(Err(Error::Unavailable))
        ));
        assert_eq!(mailbox.outstanding(), 0);
    }
}
