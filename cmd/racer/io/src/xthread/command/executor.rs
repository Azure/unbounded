//! Mailbox commands run as tasks on a nested [`LocalExecutor`] in wake order.
//! Cancellation requests never release accepted work.

use super::{Command, Completion, Mailbox};
use crate::{Error, Operation, Result, Scope, exec::LocalExecutor};
use std::{
    cell::RefCell,
    collections::{BTreeSet, HashMap},
    mem::ManuallyDrop,
    rc::Rc,
    task::{Context, Poll, Waker},
    time::Instant,
};

/// Application work only; the executor retains reply, budget, and completion credit.
pub trait Handler<W, V, B, S: ExecutionScope>: 'static {
    /// Execute borrowed policy without taking the command's completion authority.
    fn execute<'a>(
        &'a self,
        work: W,
        scope: &'a S,
        budget: Option<&'a mut B>,
    ) -> Operation<'a, V, S::Error>;
}

/// Caller policy for independent execution cancellation and deadline inspection.
pub trait ExecutionScope: Scope {
    /// Preserve request policy while creating an independent cancellation source.
    fn detached(&self) -> Result<Self, Self::Error>;

    /// Request cancellation without claiming completion.
    fn cancel(&self) -> Result<(), Self::Error>;

    /// Original caller deadline, used only as a scheduling hint.
    fn deadline(&self) -> Instant;

    /// Classify a duplicate or wrong-generation completion in application terms.
    fn stale_completion() -> Self::Error;
}

/// Worker-owned accepted commands, retained through completion even after detachment.
pub struct Executor<V, B, S: ExecutionScope> {
    tasks: ManuallyDrop<LocalExecutor>,

    active: Rc<RefCell<Active<S>>>,

    /// The first error a finished task reported, surfaced by the next poll.
    failure: Rc<RefCell<Option<S::Error>>>,

    value: std::marker::PhantomData<fn() -> (V, B)>,
}

/// Caller deadline, scopes and latest task waker of each started command.
struct Active<S> {
    next: u64,

    entries: HashMap<u64, Entry<S>>,

    /// Started commands whose caller has not yet been seen expired, by
    /// caller deadline.
    pending: BTreeSet<(Instant, u64)>,
}

struct Entry<S> {
    deadline: Instant,

    caller: S,

    scope: S,

    waker: Option<Waker>,
}

impl<V, B, S: ExecutionScope> Default for Executor<V, B, S> {
    /// Start with no accepted operations.
    fn default() -> Self {
        Self {
            tasks: ManuallyDrop::new(LocalExecutor::new(None)),
            active: Rc::new(RefCell::new(Active {
                next: 0,
                entries: HashMap::new(),
                pending: BTreeSet::new(),
            })),
            failure: Rc::new(RefCell::new(None)),
            value: std::marker::PhantomData,
        }
    }
}

impl<V: 'static, B: 'static, S: ExecutionScope + 'static> Executor<V, B, S> {
    /// Whether all started commands have actually completed.
    pub fn is_empty(&self) -> bool {
        self.tasks.is_empty()
    }

    /// Start up to `budget` queued commands and poll up to `budget` woken tasks.
    pub fn poll<W: 'static>(
        &mut self,
        mailbox: &Mailbox<W, Result<V, S::Error>, B, S>,
        cx: &mut Context<'_>,
        budget: usize,
        handler: Rc<impl Handler<W, V, B, S>>,
    ) -> Result<(), S::Error> {
        mailbox.register(cx.waker());
        for _ in 0..budget {
            let Some(command) = mailbox.pop() else {
                break;
            };
            self.start(command, handler.clone())?;
        }
        self.wake_expired();
        self.tasks.run_ready(budget);
        // Registered after this turn's spawns and polls so they do not wake
        // the lane again; anything queued meanwhile is caught below.
        self.tasks.set_poll_owner(cx.waker());
        if let Some(error) = self.failure.borrow_mut().take() {
            return Err(error);
        }
        if budget != 0 && (self.tasks.has_ready() || mailbox.has_queued()) {
            cx.waker().wake_by_ref();
        }
        Ok(())
    }

    /// Spawn one accepted command. The task cancels its detached scope when
    /// the caller cancels or abandons delivery, and always publishes completion.
    fn start<W: 'static>(
        &self,
        command: Command<W, Result<V, S::Error>, B, S>,
        handler: Rc<impl Handler<W, V, B, S>>,
    ) -> Result<(), S::Error> {
        let scope = command.scope.detached()?;
        let key = {
            let mut active = self.active.borrow_mut();
            let key = active.next;
            active.next += 1;
            let deadline = command.scope.deadline();
            active.entries.insert(
                key,
                Entry {
                    deadline,
                    caller: command.scope.clone(),
                    scope: scope.clone(),
                    waker: None,
                },
            );
            active.pending.insert((deadline, key));
            key
        };
        let active = self.active.clone();
        let failure = self.failure.clone();
        self.tasks.spawn_detached(async move {
            let Command {
                generation,
                work,
                scope: caller,
                mut budget,
                reply,
                permit,
            } = command;
            let cancellation = caller.cancel_wait();
            let value = if reply.is_abandoned() {
                Err(Error::Canceled.into())
            } else {
                let mut operation = handler.execute(work, &scope, budget.as_mut());
                std::future::poll_fn(|cx| {
                    if let Some(entry) = active.borrow_mut().entries.get_mut(&key)
                        && !entry
                            .waker
                            .as_ref()
                            .is_some_and(|w| w.will_wake(cx.waker()))
                    {
                        entry.waker = Some(cx.waker().clone());
                    }
                    if let Some(cancellation) = &cancellation {
                        cancellation.register(cx.waker());
                    }
                    reply.register_producer(cx.waker());
                    if reply.is_abandoned() || caller.check().is_err() {
                        let _ = scope.cancel();
                    }
                    operation.as_mut().poll(cx)
                })
                .await
            };
            let completed = reply.complete(generation, Completion { value, budget });
            drop(permit);
            let mut active = active.borrow_mut();
            if let Some(entry) = active.entries.remove(&key) {
                active.pending.remove(&(entry.deadline, key));
            }
            drop(active);
            if completed.is_err() {
                failure.borrow_mut().get_or_insert_with(S::stale_completion);
            }
        });
        Ok(())
    }

    /// Cancel started work and explicitly complete unstarted commands on expired drain.
    pub fn poll_drain<W: 'static>(
        &mut self,
        mailbox: &Mailbox<W, Result<V, S::Error>, B, S>,
        scope: &S,
        cx: &mut Context<'_>,
        handler: Rc<impl Handler<W, V, B, S>>,
    ) -> Poll<Result<(), S::Error>> {
        mailbox.stop_admission();
        if scope.check().is_err() {
            self.cancel(mailbox);
        }
        self.poll(mailbox, cx, 64, handler)?;
        if mailbox.outstanding() == 0 {
            Poll::Ready(Ok(()))
        } else {
            Poll::Pending
        }
    }

    /// Cancel started work and explicitly complete unstarted commands on expired drain.
    fn cancel<W>(&self, mailbox: &Mailbox<W, Result<V, S::Error>, B, S>) {
        // Cancellation alone may not wake an operation, so wake every task.
        let started: Vec<(S, Option<Waker>)> = self
            .active
            .borrow()
            .entries
            .values()
            .map(|entry| (entry.scope.clone(), entry.waker.clone()))
            .collect();
        for (scope, waker) in started {
            let _ = scope.cancel();
            if let Some(waker) = waker {
                waker.wake();
            }
        }
        Self::reject_queued(mailbox, Error::Canceled.into());
    }

    /// Fence unstarted work by non-submission, returning the exact retained budget.
    pub fn reject_queued<W>(mailbox: &Mailbox<W, Result<V, S::Error>, B, S>, error: S::Error) {
        for mut command in mailbox.take_queued() {
            let _ = command.reply.complete(
                command.generation,
                Completion {
                    value: Err(error),
                    budget: command.budget.take(),
                },
            );
        }
    }

    /// Wake started tasks whose caller expired, earliest deadline first, so
    /// they cancel their detached scope even when nothing else wakes them.
    /// Each is woken once and then leaves [`Self::next_deadline`].
    fn wake_expired(&self) {
        let mut wakers = Vec::new();
        {
            let mut active = self.active.borrow_mut();
            while let Some(&(deadline, key)) = active.pending.first() {
                let Some(entry) = active.entries.get(&key) else {
                    active.pending.remove(&(deadline, key));
                    continue;
                };
                if entry.caller.check().is_ok() {
                    break;
                }
                wakers.extend(entry.waker.clone());
                active.pending.remove(&(deadline, key));
            }
        }
        for waker in wakers {
            waker.wake();
        }
    }

    /// Earliest caller deadline across started commands whose expiry has not
    /// yet woken them. Queued commands wake the driver on submission, so they
    /// start before their deadlines matter.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.active
            .borrow()
            .pending
            .first()
            .map(|&(deadline, _)| deadline)
    }

    /// Drop accepted tasks only after the simulated operating system's crash cut.
    /// Test-only: production never discards accepted work.
    #[doc(hidden)]
    pub fn simulation_crash(&mut self) {
        self.tasks.abandon();
        let mut active = self.active.borrow_mut();
        active.entries.clear();
        active.pending.clear();
    }
}

impl<V, B, S: ExecutionScope> Drop for Executor<V, B, S> {
    /// Fail closed on teardown misuse: cancellation cannot free live I/O owners,
    /// so unfinished tasks are leaked rather than dropped.
    fn drop(&mut self) {
        if self.tasks.is_empty() {
            // SAFETY: `tasks` is never used again after this drop.
            unsafe { ManuallyDrop::drop(&mut self.tasks) };
        }
    }
}

/// Scheduling and fence regression tests for the mailbox executor.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{cancel::Cancellation, xthread::tests::WakeCounter};
    use std::{
        cell::RefCell,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        task::Waker,
    };

    /// Execution policy with independent accepted cancellation and a deadline
    /// the test expires by hand, which wakes nothing.
    #[derive(Clone)]
    struct TestScope(Cancellation, Arc<AtomicBool>);
    impl Scope for TestScope {
        /// Use portable runtime failures in ownership fixtures.
        type Error = Error;

        /// Reject cancellation without manufacturing a completion fence.
        fn check(&self) -> Result<()> {
            if self.0.is_canceled() {
                Err(Error::Canceled)
            } else if self.1.load(Ordering::Relaxed) {
                Err(Error::DeadlineExceeded)
            } else {
                Ok(())
            }
        }

        /// Supply the operation-owned wake subscription source.
        fn cancel_token(&self) -> Option<&crate::CancelToken> {
            Some(self.0.token())
        }
    }
    impl ExecutionScope for TestScope {
        /// Give accepted work independent cancellation ownership.
        fn detached(&self) -> Result<Self> {
            Ok(Self(Cancellation::new()?, self.1.clone()))
        }

        /// Notify the accepted scope.
        fn cancel(&self) -> Result<()> {
            self.0.cancel()
        }

        /// Provide a scheduling hint for these deadline-free fixtures.
        fn deadline(&self) -> Instant {
            Instant::now()
        }

        /// Identify invalid completion authority.
        fn stale_completion() -> Error {
            Error::InvalidInput
        }
    }

    /// Construct independent cancellation without any application resources.
    fn scope() -> TestScope {
        TestScope(Cancellation::new().unwrap(), Arc::default())
    }

    /// Returns application failures without acquiring completion authority.
    struct Echo;
    impl Handler<Result<usize>, usize, usize, TestScope> for Echo {
        /// Spend one credit and preserve the caller's chosen outcome.
        fn execute<'a>(
            &'a self,
            work: Result<usize>,
            _: &'a TestScope,
            budget: Option<&'a mut usize>,
        ) -> Operation<'a, usize> {
            Box::pin(async move {
                *budget.unwrap() += 1;
                work
            })
        }
    }

    /// Records each poll and the detached scope, finishing only once released.
    #[derive(Default)]
    struct Gate {
        polls: RefCell<Vec<usize>>,
        scopes: RefCell<Vec<TestScope>>,
        wakers: RefCell<Vec<Option<Waker>>>,
        released: RefCell<Vec<bool>>,
    }
    impl Handler<usize, (), (), TestScope> for Gate {
        /// Pend until the test releases this id, recording every poll.
        fn execute<'a>(
            &'a self,
            id: usize,
            scope: &'a TestScope,
            _: Option<&'a mut ()>,
        ) -> Operation<'a, ()> {
            self.scopes.borrow_mut().push(scope.clone());
            if self.released.borrow().len() <= id {
                self.released.borrow_mut().resize(id + 1, false);
                self.wakers.borrow_mut().resize(id + 1, None);
            }
            Box::pin(std::future::poll_fn(move |cx| {
                self.polls.borrow_mut().push(id);
                if self.released.borrow()[id] {
                    return Poll::Ready(Ok(()));
                }
                self.wakers.borrow_mut()[id] = Some(cx.waker().clone());
                Poll::Pending
            }))
        }
    }
    impl Gate {
        /// Let `id` finish and wake its task.
        fn release(&self, id: usize) {
            self.released.borrow_mut()[id] = true;
            self.wake(id);
        }

        /// Wake `id` without letting it finish.
        fn wake(&self, id: usize) {
            if let Some(waker) = self.wakers.borrow()[id].clone() {
                waker.wake();
            }
        }
    }

    type GateMailbox = Mailbox<usize, Result<()>, (), TestScope>;

    /// An installed mailbox with room for `capacity` commands.
    fn gate_mailbox(capacity: usize) -> Arc<GateMailbox> {
        let mailbox = Arc::new(Mailbox::new(capacity).unwrap());
        mailbox.install().unwrap();
        mailbox
    }

    /// Success, application failure, and queued abandonment retain the exact budget.
    #[test]
    fn handler_completion_and_queued_cancellation_preserve_credit_and_budget() {
        for result in [Ok(42), Err(Error::Io)] {
            let mailbox = Arc::new(Mailbox::new(1).unwrap());
            mailbox.install().unwrap();
            let scope = scope();
            let receipt = mailbox.submit(1, result, &scope, Some(8)).unwrap();
            let mut executor = Executor::default();
            let mut cx = Context::from_waker(std::task::Waker::noop());
            executor.poll(&mailbox, &mut cx, 1, Rc::new(Echo)).unwrap();
            assert!(executor.is_empty());
            assert_eq!(mailbox.outstanding(), 1);
            let Poll::Ready(Ok(completion)) = receipt.poll_completion(&mut cx) else {
                panic!("missing completion");
            };
            assert_eq!(completion.value, result);
            assert_eq!(completion.budget, Some(9));
            drop(receipt);
            assert_eq!(mailbox.outstanding(), 0);
            let receipt = mailbox.submit(2, result, &scope, Some(10)).unwrap();
            scope.cancel().unwrap();
            assert!(
                executor
                    .poll_drain(&mailbox, &scope, &mut cx, Rc::new(Echo))
                    .is_pending()
            );
            let Poll::Ready(Ok(completion)) = receipt.poll_completion(&mut cx) else {
                panic!("missing queued fence");
            };
            assert_eq!(completion.value, Err(Error::Canceled));
            assert_eq!(completion.budget, Some(10));
            drop(receipt);
            assert_eq!(
                executor.poll_drain(&mailbox, &scope, &mut cx, Rc::new(Echo)),
                Poll::Ready(Ok(()))
            );
        }
    }

    /// Misordered owner drop never releases the live command's producer credit.
    #[test]
    fn executor_drop_fails_closed_for_unfenced_operations() {
        let mailbox = gate_mailbox(1);
        let receipt = mailbox.submit(0, 0, &scope(), None).unwrap();
        let mut executor = Executor::default();
        let mut cx = Context::from_waker(Waker::noop());
        executor
            .poll(&mailbox, &mut cx, 1, Rc::new(Gate::default()))
            .unwrap();
        assert!(!executor.is_empty());
        drop(executor);
        assert!(receipt.poll_completion(&mut cx).is_pending());
        drop(receipt);
        assert_eq!(mailbox.outstanding(), 1);
        assert_eq!(mailbox.uninstall(), Err(Error::Unavailable));
        assert_eq!(mailbox.install(), Err(Error::InvalidConfiguration));
    }

    /// Expired shutdown cancels and wakes active work, but detached receipts cannot release it.
    #[test]
    fn expired_drain_keeps_active_work_until_its_completion_fence() {
        let mailbox = gate_mailbox(1);
        let gate = Rc::new(Gate::default());
        let mut executor = Executor::default();
        let receipt = mailbox.submit(0, 0, &scope(), None).unwrap();
        let mut cx = Context::from_waker(Waker::noop());
        executor.poll(&mailbox, &mut cx, 1, gate.clone()).unwrap();
        assert_eq!(&*gate.polls.borrow(), &[0]);
        let shutdown = scope();
        shutdown.cancel().unwrap();
        assert!(
            executor
                .poll_drain(&mailbox, &shutdown, &mut cx, gate.clone())
                .is_pending()
        );
        assert_eq!(gate.scopes.borrow()[0].check(), Err(Error::Canceled));
        assert_eq!(
            &*gate.polls.borrow(),
            &[0, 0],
            "cancellation wakes the task"
        );
        assert!(receipt.poll_completion(&mut cx).is_pending());
        drop(receipt);
        assert_eq!(mailbox.outstanding(), 1);
        assert!(
            executor
                .poll_drain(&mailbox, &shutdown, &mut cx, gate.clone())
                .is_pending()
        );
        gate.release(0);
        assert_eq!(
            executor.poll_drain(&mailbox, &shutdown, &mut cx, gate.clone()),
            Poll::Ready(Ok(()))
        );
        assert!(executor.is_empty());
        assert_eq!(mailbox.outstanding(), 0);
        mailbox.uninstall().unwrap();
    }

    /// Caller cancellation and abandoned delivery wake the task, which cancels
    /// its detached scope but still waits for the operation to finish.
    #[test]
    fn caller_cancel_and_abandonment_cancel_the_detached_scope() {
        for abandon in [false, true] {
            let mailbox = gate_mailbox(1);
            let gate = Rc::new(Gate::default());
            let mut executor = Executor::default();
            let caller = scope();
            let receipt = mailbox.submit(0, 0, &caller, None).unwrap();
            let mut cx = Context::from_waker(Waker::noop());
            executor.poll(&mailbox, &mut cx, 1, gate.clone()).unwrap();
            assert!(gate.scopes.borrow()[0].check().is_ok());
            if abandon {
                drop(receipt);
            } else {
                caller.cancel().unwrap();
                drop(receipt);
            }
            executor.poll(&mailbox, &mut cx, 1, gate.clone()).unwrap();
            assert_eq!(&*gate.polls.borrow(), &[0, 0]);
            assert_eq!(gate.scopes.borrow()[0].check(), Err(Error::Canceled));
            assert_eq!(mailbox.outstanding(), 1);
            gate.release(0);
            executor.poll(&mailbox, &mut cx, 1, gate.clone()).unwrap();
            assert!(executor.is_empty());
            assert_eq!(mailbox.outstanding(), 0);
        }
    }

    /// A caller deadline that passes without any wake still wakes the task
    /// once, which cancels its detached scope, and then stops bounding the
    /// lane's park while the operation finishes.
    #[test]
    fn expired_caller_wakes_its_task_once() {
        let mailbox = gate_mailbox(2);
        let gate = Rc::new(Gate::default());
        let mut executor = Executor::default();
        let caller = scope();
        let other = scope();
        let receipts = [
            mailbox.submit(0, 0, &caller, None).unwrap(),
            mailbox.submit(1, 1, &other, None).unwrap(),
        ];
        let mut cx = Context::from_waker(Waker::noop());
        executor.poll(&mailbox, &mut cx, 2, gate.clone()).unwrap();
        assert_eq!(&*gate.polls.borrow(), &[0, 1]);
        assert!(executor.next_deadline().is_some());
        executor.poll(&mailbox, &mut cx, 2, gate.clone()).unwrap();
        assert_eq!(&*gate.polls.borrow(), &[0, 1], "live callers stay quiet");
        caller.1.store(true, Ordering::Relaxed);
        executor.poll(&mailbox, &mut cx, 2, gate.clone()).unwrap();
        assert_eq!(&*gate.polls.borrow(), &[0, 1, 0]);
        assert_eq!(gate.scopes.borrow()[0].check(), Err(Error::Canceled));
        assert!(gate.scopes.borrow()[1].check().is_ok());
        executor.poll(&mailbox, &mut cx, 2, gate.clone()).unwrap();
        assert_eq!(&*gate.polls.borrow(), &[0, 1, 0], "woken only once");
        other.1.store(true, Ordering::Relaxed);
        executor.poll(&mailbox, &mut cx, 2, gate.clone()).unwrap();
        assert_eq!(&*gate.polls.borrow(), &[0, 1, 0, 1]);
        assert_eq!(executor.next_deadline(), None);
        gate.release(0);
        gate.release(1);
        executor.poll(&mailbox, &mut cx, 2, gate.clone()).unwrap();
        assert!(executor.is_empty());
        drop(receipts);
        assert_eq!(mailbox.outstanding(), 0);
    }

    /// Only woken tasks run, in wake order, and a blocked task stays quiet.
    #[test]
    fn tasks_run_in_wake_order_and_blocked_tasks_are_quiet() {
        let mailbox = gate_mailbox(4);
        let gate = Rc::new(Gate::default());
        let mut executor = Executor::default();
        let count = Arc::new(WakeCounter::default());
        let waker = Waker::from(count.clone());
        let mut cx = Context::from_waker(&waker);
        let receipts: Vec<_> = (0..3)
            .map(|id| mailbox.submit(id as u64, id, &scope(), None).unwrap())
            .collect();
        executor.poll(&mailbox, &mut cx, 0, gate.clone()).unwrap();
        assert!(gate.polls.borrow().is_empty(), "zero budget does no work");
        executor.poll(&mailbox, &mut cx, 64, gate.clone()).unwrap();
        assert_eq!(&*gate.polls.borrow(), &[0, 1, 2]);
        let quiet = count.count();
        executor.poll(&mailbox, &mut cx, 64, gate.clone()).unwrap();
        assert_eq!(&*gate.polls.borrow(), &[0, 1, 2]);
        assert_eq!(count.count(), quiet, "pending tasks are not runnable work");
        gate.wake(2);
        gate.wake(0);
        assert!(count.count() > quiet, "a task wake wakes the lane");
        executor.poll(&mailbox, &mut cx, 64, gate.clone()).unwrap();
        assert_eq!(&*gate.polls.borrow(), &[0, 1, 2, 2, 0]);
        for id in 0..3 {
            gate.release(id);
        }
        executor.poll(&mailbox, &mut cx, 64, gate.clone()).unwrap();
        assert!(executor.is_empty());
        drop(receipts);
        assert_eq!(mailbox.outstanding(), 0);
    }

    /// Woken tasks beyond the budget re-wake the lane for another turn.
    #[test]
    fn ready_tasks_beyond_budget_rewake_lane() {
        let mailbox = gate_mailbox(3);
        let gate = Rc::new(Gate::default());
        let mut executor = Executor::default();
        let count = Arc::new(WakeCounter::default());
        let waker = Waker::from(count.clone());
        let mut cx = Context::from_waker(&waker);
        let receipts: Vec<_> = (0..3)
            .map(|id| mailbox.submit(id as u64, id, &scope(), None).unwrap())
            .collect();
        executor.poll(&mailbox, &mut cx, 2, gate.clone()).unwrap();
        assert_eq!(&*gate.polls.borrow(), &[0, 1]);
        let before = count.count();
        executor.poll(&mailbox, &mut cx, 2, gate.clone()).unwrap();
        assert_eq!(&*gate.polls.borrow(), &[0, 1, 2]);
        assert!(count.count() >= before);
        let before = count.count();
        for id in 0..3 {
            gate.release(id);
        }
        executor.poll(&mailbox, &mut cx, 2, gate.clone()).unwrap();
        assert!(count.count() > before, "lane must re-wake for ready work");
        executor.poll(&mailbox, &mut cx, 2, gate.clone()).unwrap();
        assert!(executor.is_empty());
        drop(receipts);
        assert_eq!(mailbox.outstanding(), 0);
    }
}
