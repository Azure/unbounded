//! Explicitly polled worker tasks, cooperative turns, and retries.
//!
//! The caller supplies capacity and polling budgets, handles task results, and owns
//! shutdown fencing. Owners pass queues explicitly; queues and permits retain their
//! original owner across nested scopes. Queues run tasks on racer-io's local
//! executor; no application policy is hidden here. For example, a local proxy can drive detached cache writes alongside I/O.

use racer_io::{Error, Result, Scope, scoped::ReactorWake};
use std::{
    cell::Cell,
    future::Future,
    pin::Pin,
    rc::Rc,
    sync::Arc,
    task::{Context, Poll, Wake, Waker},
    thread,
};

/// A local task. The caller must handle its outcome before returning unit.
type Task = Pin<Box<dyn Future<Output = ()> + 'static>>;

/// Poll an optional local task once and clear its slot before returning a result.
/// Pending tasks retain their owner; absent tasks and pending tasks return None.
/// No scope, result-handling, scheduling, or shutdown policy is added.
pub fn poll_task<F: Future + ?Sized>(
    task: &mut Option<Pin<Box<F>>>,
    cx: &mut Context<'_>,
) -> Option<F::Output> {
    match task.as_mut()?.as_mut().poll(cx) {
        Poll::Pending => None,
        Poll::Ready(result) => {
            task.take();
            Some(result)
        }
    }
}

/// A bounded queue, including reservations not yet submitted. Zero disables admission.
/// Tasks run on a nested [`LocalExecutor`] in wake order, so a turn costs the
/// tasks it polls, not the tasks it holds.
///
/// Queues cannot move between workers:
/// ```compile_fail
/// use crate::drivers::DriverQueue;
/// fn require_send<T: Send>() {}
/// require_send::<DriverQueue>();
/// ```
pub struct DriverQueue {
    capacity: usize,

    /// Submitted tasks plus unused reservations.
    count: Rc<Cell<usize>>,

    executor: LocalExecutor,

    polling: Cell<bool>,
}

use racer_io::exec::LocalExecutor;

impl DriverQueue {
    /// Create an empty queue with a bound covering both tasks and reservations.
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            count: Rc::new(Cell::new(0)),
            executor: LocalExecutor::new(None),
            polling: Cell::new(false),
        }
    }

    /// Destroy queued tasks without polling them, including tasks their destructors
    /// submit. Owners call this when their worker is dropped: tasks commonly retain
    /// services that retain this queue, so dropping the handle alone would leak the
    /// cycle. Outstanding permits retain their reservations. Call outside a turn.
    pub fn abandon(&self) {
        self.executor.abandon();
    }

    /// Reserve capacity in this queue. Exhausted capacity is Overloaded and zero
    /// capacity disables admission. Dropping an unused permit returns capacity.
    pub fn reserve(self: &Rc<Self>) -> Result<Permit> {
        if self.count.get() >= self.capacity {
            return Err(Error::Overloaded);
        }
        self.count.set(self.count.get() + 1);
        Ok(Permit {
            queue: self.clone(),
            reserved: true,
        })
    }

    /// Reserve capacity and submit a task to this queue.
    #[cfg(test)]
    fn spawn(self: &Rc<Self>, driver: Task) -> Result<()> {
        self.reserve()?.submit(driver);
        Ok(())
    }

    /// Count submitted tasks and unused reservations, including sleeping tasks.
    pub fn pending(&self) -> usize {
        self.count.get()
    }

    /// Give at most budget woken tasks a turn, in wake order, deferring
    /// children to a later turn. Recursive calls are ignored and remaining
    /// runnable work wakes the owner.
    pub fn poll(&self, cx: &mut Context<'_>, budget: usize) {
        // Reject nested turns before touching the outer owner's wake registration.
        let Ok(_turn) = Busy::try_enter(&self.polling) else {
            return;
        };
        self.executor.set_poll_owner(cx.waker());
        self.executor.run_ready(budget);
        if budget != 0 && self.executor.has_ready() {
            cx.waker().wake_by_ref();
        }
    }
}

/// Holds one unit of queue capacity for a submitted task and returns it
/// before the task's future is destroyed, so destructors may resubmit.
struct Counted {
    future: Option<Task>,

    count: Rc<Cell<usize>>,
}

impl Future for Counted {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let Some(future) = self.future.as_mut() else {
            return Poll::Ready(());
        };
        if future.as_mut().poll(cx).is_pending() {
            return Poll::Pending;
        }
        self.count.set(self.count.get() - 1);
        let future = self.future.take();
        drop(future);
        Poll::Ready(())
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        if let Some(future) = self.future.take() {
            self.count.set(self.count.get() - 1);
            drop(future);
        }
    }
}

/// A reservation bound to its original worker queue.
/// ```compile_fail
/// use crate::drivers::Permit;
/// fn require_send<T: Send>() {}
/// require_send::<Permit>();
/// ```
pub struct Permit {
    queue: Rc<DriverQueue>,

    reserved: bool,
}

impl Permit {
    /// Discard the outcome, but retain the completed future until queue capacity
    /// has been released. An async wrapper would destroy it during its final poll.
    pub fn submit_detached<F: Future + 'static>(self, driver: F) {
        self.submit(Box::pin(Detached(driver)));
    }

    /// Transfer this reservation to a task and notify the queue's polling owner.
    fn submit(mut self, driver: Task) {
        self.reserved = false;
        self.queue.executor.spawn_detached(Counted {
            future: Some(driver),
            count: self.queue.count.clone(),
        });
    }
}

/// Discards a result without dropping the completed future during its final poll.
struct Detached<F>(F);

impl<F: Future> Future for Detached<F> {
    /// Detached tasks report results through caller-owned side effects.
    type Output = ();

    /// Discard the output while retaining the pinned future until capacity is returned.
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        // SAFETY: the inner future stays pinned until Detached is destroyed.
        unsafe { self.map_unchecked_mut(|this| &mut this.0) }
            .poll(cx)
            .map(|_| ())
    }
}

impl Drop for Permit {
    /// Return only unused reservations; submitted tasks retain their queue capacity.
    fn drop(&mut self) {
        if self.reserved {
            self.queue.count.set(self.queue.count.get() - 1);
        }
    }
}

pub use racer_io::exec::Busy;

/// Yield exactly one cooperative turn, waking the current task for its next poll.
pub use racer_io::exec::yield_now;

/// Poll after registering cancellation and checking caller-owned scope policy.
///
/// The caller must arrange deadline polling; this does not create a timer or
/// self-wake. Do not use it to truncate an operation's required completion fence.
pub async fn poll_scoped<S: Scope, T, E: Into<S::Error>>(
    scope: &S,
    mut poll: impl FnMut(&mut Context<'_>) -> Poll<Result<T, E>>,
) -> Result<T, S::Error> {
    let cancellation = scope.cancel_wait();
    std::future::poll_fn(|cx| {
        if let Some(cancellation) = &cancellation {
            cancellation.register(cx.waker());
        }
        scope.check()?;
        poll(cx).map_err(Into::into)
    })
    .await
}

/// Wake this thread and, optionally, interrupt its reactor wait. No thread is spawned.
pub fn thread_waker(reactor: Option<ReactorWake>) -> Waker {
    Waker::from(Arc::new(ThreadWake(thread::current(), reactor)))
}

/// Routes a task wake to both a parked thread and its optional reactor wait.
struct ThreadWake(thread::Thread, Option<ReactorWake>);

impl Wake for ThreadWake {
    /// Forward an owned wake through the shared thread and reactor notification path.
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    /// Unpark the owner thread and interrupt its optional reactor wait.
    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
        if let Some(reactor) = &self.1 {
            let _ = reactor.wake();
        }
    }
}

/// Pure queue ownership, capacity, wake gating, and callback reentry regressions.
#[cfg(test)]
mod tests {
    use super::*;
    use futures::{channel::oneshot, task::noop_waker};
    use racer_io::exec::Runnable;
    use std::cell::RefCell;

    thread_local! {
        /// The queue reached by stateless or Send test wakers. Production queues are
        /// always passed explicitly; only these waker callbacks need a lookup.
        static QUEUE: RefCell<Option<Rc<DriverQueue>>> = const { RefCell::new(None) };
    }

    /// Make a queue reachable from this thread's test waker callbacks.
    fn install(queue: &Rc<DriverQueue>) {
        QUEUE.with(|current| current.replace(Some(queue.clone())));
    }

    /// The queue installed for this thread's test waker callbacks.
    fn fixture() -> Rc<DriverQueue> {
        QUEUE.with(|queue| queue.borrow().clone()).unwrap()
    }

    /// Nested polling cannot steal the outer owner's notifications for ready backlog.
    #[test]
    fn budget_backlog_wakes_outer_owner_and_nested_poll_cannot_replace_it() {
        let queue = Rc::new(DriverQueue::new(2));
        let nested = Arc::new(WakeCount::default());
        let nested_waker = Waker::from(nested.clone());
        let inner = queue.clone();
        queue
            .spawn(Box::pin(async move {
                inner.poll(&mut Context::from_waker(&nested_waker), 1);
            }))
            .unwrap();
        queue.spawn(Box::pin(async {})).unwrap();
        let outer = Arc::new(WakeCount::default());
        let waker = Waker::from(outer.clone());
        let mut cx = Context::from_waker(&waker);
        queue.poll(&mut cx, 1);
        assert_eq!(outer.count(), 1);
        queue.spawn(Box::pin(async {})).unwrap();
        assert_eq!(outer.count(), 2);
        assert_eq!(nested.count(), 0);
        queue.poll(&mut cx, 2);
        assert_eq!(queue.pending(), 0);
        assert_eq!(outer.count(), 2);
    }

    /// Retired owner wakers can reenter submission and polling without borrow conflicts.
    #[test]
    fn replacing_owner_drops_waker_outside_queue_borrows() {
        /// Submits replacement work when the queue discards its previous owner.
        struct OnDrop;

        impl std::task::Wake for OnDrop {
            /// Reject a wake when replacement should only dispose of the owner.
            fn wake(self: Arc<Self>) {
                panic!("idle queue must not wake its retired owner");
            }
        }

        impl Drop for OnDrop {
            /// Reenter submission and attempt a nested polling turn.
            fn drop(&mut self) {
                // Submission reads the owner; nested polling must be rejected
                // without any owner or driver-table borrow held by its caller.
                let queue = fixture();
                queue.spawn(Box::pin(async {})).unwrap();
                queue.poll(&mut Context::from_waker(Waker::noop()), 1);
            }
        }
        let queue = Rc::new(DriverQueue::new(1));
        install(&queue);
        queue.poll(&mut Context::from_waker(&Waker::from(Arc::new(OnDrop))), 0);
        queue.poll(&mut Context::from_waker(Waker::noop()), 1);
        assert_eq!(queue.pending(), 0);
    }

    /// Detached results do not destroy their future before queue capacity is returned.
    #[test]
    fn completed_operation_is_dropped_after_releasing_capacity() {
        /// Completes with an ignored failure and checks admission when destroyed.
        struct Complete(Rc<DriverQueue>);

        impl Future for Complete {
            /// A deliberately ignored application error exercises detached results.
            type Output = std::result::Result<(), &'static str>;

            /// Return a failure without releasing the future's ownership yet.
            fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Self::Output> {
                Poll::Ready(Err("detached failure"))
            }
        }

        impl Drop for Complete {
            /// Verify the completed task's slot is available despite other reservations.
            fn drop(&mut self) {
                assert_eq!(self.0.pending(), 1023);
                assert!(self.0.reserve().is_ok());
            }
        }
        let queue = Rc::new(DriverQueue::new(1024));
        let permits: Vec<_> = (0..1023).map(|_| queue.reserve().unwrap()).collect();
        queue
            .reserve()
            .unwrap()
            .submit_detached(Complete(queue.clone()));
        queue.poll(&mut Context::from_waker(futures::task::noop_waker_ref()), 1);
        drop(permits);
        assert_eq!(queue.pending(), 0);
    }

    /// Sleeping tasks receive no extra polls until their own readiness waker fires.
    #[test]
    fn blocked_driver_is_not_repolled_until_its_own_wake() {
        let queue = Rc::new(DriverQueue::new(4));
        let polls = Rc::new(Cell::new(0));
        let observed = polls.clone();
        let wake = Rc::new(RefCell::new(None::<Waker>));
        let saved = wake.clone();
        queue
            .spawn(Box::pin(std::future::poll_fn(move |cx| {
                observed.set(observed.get() + 1);
                *saved.borrow_mut() = Some(cx.waker().clone());
                Poll::Pending
            })))
            .unwrap();
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        for _ in 0..100 {
            queue.poll(&mut cx, 64);
        }
        assert_eq!(polls.get(), 1);
        wake.borrow().as_ref().unwrap().wake_by_ref();
        queue.poll(&mut cx, 64);
        assert_eq!(polls.get(), 2);
        queue.abandon();
        assert_eq!(queue.pending(), 0);
    }

    /// Transfer every sleeping task's wake destination without spending polling budget.
    fn assert_sleeping_owner_transfer(budget: usize) {
        let queue = Rc::new(DriverQueue::new(2));
        let polls = Rc::new([Cell::new(0), Cell::new(0)]);
        let saved = Rc::new(RefCell::new(Vec::new()));
        for index in 0..2 {
            let polls = polls.clone();
            let saved = saved.clone();
            queue
                .spawn(Box::pin(std::future::poll_fn(move |cx| {
                    polls[index].set(polls[index].get() + 1);
                    saved.borrow_mut().push(cx.waker().clone());
                    Poll::Pending
                })))
                .unwrap();
        }
        let first = Arc::new(WakeCount::default());
        let second = Arc::new(WakeCount::default());
        let w1 = Waker::from(first.clone());
        let w2 = Waker::from(second.clone());
        queue.poll(&mut Context::from_waker(&w1), 2);
        queue.poll(&mut Context::from_waker(&w2), budget);
        assert_eq!([polls[0].get(), polls[1].get()], [1, 1]);
        assert_eq!(first.count(), 0);
        assert_eq!(second.count(), 0);

        // The second sleeper is outside either transfer budget. Its saved waker
        // must remain Send and notify B even though its future last polled under A.
        let wake = saved.borrow()[1].clone();
        std::thread::spawn(move || wake.wake()).join().unwrap();
        assert_eq!(first.count(), 0);
        assert_eq!(second.count(), 1);
        queue.poll(&mut Context::from_waker(&w2), 2);
        assert_eq!([polls[0].get(), polls[1].get()], [1, 2]);
        assert_eq!(queue.pending(), 2);
    }

    /// A reduced budget cannot strand a sleeper with the retired polling owner.
    #[test]
    fn owner_transfer_refreshes_sleepers_outside_poll_budget() {
        assert_sleeping_owner_transfer(1);
    }

    /// A zero-budget turn transfers wake ownership without polling any task.
    #[test]
    fn zero_budget_transfers_sleeping_task_owners() {
        assert_sleeping_owner_transfer(0);
    }

    /// Owner registration callbacks may reenter without queue borrows or nested turns.
    #[test]
    fn owner_refresh_callbacks_run_outside_queue_borrows() {
        use std::task::{RawWaker, RawWakerVTable};

        /// Inspect and reenter the fixture queue from arbitrary waker callbacks.
        fn reenter() {
            let queue = fixture();
            drop(queue.reserve().unwrap());
            assert!(queue.polling.get());
            queue.poll(&mut Context::from_waker(Waker::noop()), 0);
        }

        /// Cloning a stateless waker invokes caller code during registration.
        unsafe fn clone(_: *const ()) -> RawWaker {
            reenter();
            RawWaker::new(std::ptr::null(), &VTABLE)
        }

        /// Waking or retiring a stateless waker can also reenter the queue.
        unsafe fn callback(_: *const ()) {
            reenter();
        }

        static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, callback, callback, callback);

        let queue = Rc::new(DriverQueue::new(3));
        install(&queue);
        let saved = Rc::new(RefCell::new(Vec::new()));
        for _ in 0..2 {
            let saved = saved.clone();
            queue
                .spawn(Box::pin(std::future::poll_fn(move |cx| {
                    saved.borrow_mut().push(cx.waker().clone());
                    cx.waker().wake_by_ref();
                    Poll::Pending
                })))
                .unwrap();
        }
        // SAFETY: callbacks use no raw data and access only this test's fixture
        // queue. The stateless waker owns no allocation and can be cloned freely.
        let waker = unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) };
        queue.poll(&mut Context::from_waker(&waker), 2);
        queue.poll(&mut Context::from_waker(&waker), 0);
        queue.poll(&mut Context::from_waker(Waker::noop()), 0);
        // Drop the caller's copy within a turn as well, matching the fixture's
        // callback assertions without leaving a raw waker in any sleeping task.
        let _turn = Busy::try_enter(&queue.polling).unwrap();
        drop(waker);
    }

    /// Permits keep their original worker and children wait for its next polling turn.
    #[test]
    fn workers_isolate_permits_children_and_capacity_on_one_thread() {
        let a = Rc::new(DriverQueue::new(2));
        let b = Rc::new(DriverQueue::new(3));
        let permit = a.reserve().unwrap();
        let completed = Rc::new(Cell::new(false));
        let child = completed.clone();
        let owner = a.clone();
        {
            permit.submit(Box::pin(async move {
                owner
                    .spawn(Box::pin(async move {
                        child.set(true);
                    }))
                    .unwrap();
            }));
            let permits: Vec<_> = (0..3).map(|_| b.reserve().unwrap()).collect();
            assert!(matches!(b.reserve(), Err(Error::Overloaded)));
            assert_eq!(a.pending(), 1);
            drop(permits);
        }
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        b.poll(&mut cx, 8);
        assert!(!completed.get());
        assert_eq!(b.pending(), 0);
        a.poll(&mut cx, 8);
        assert!(!completed.get());
        assert_eq!(a.pending(), 1);
        a.poll(&mut cx, 8);
        assert!(completed.get());
        assert_eq!(a.pending(), 0);
    }

    /// Losing a request receiver does not release or stop its accepted operation.
    #[test]
    fn owned_operation_progresses_after_request_receiver_disappears() {
        let queue = Rc::new(DriverQueue::new(1));
        let complete = Rc::new(Cell::new(false));
        let observed = complete.clone();
        let (completion, fence) = oneshot::channel::<()>();
        let (reply, reader) = oneshot::channel::<()>();
        queue
            .spawn(Box::pin(async move {
                fence.await.unwrap();
                observed.set(true);
                let _ = reply.send(());
            }))
            .unwrap();
        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);
        queue.poll(&mut cx, 8);
        drop(reader);
        assert!(!complete.get());
        assert_eq!(queue.pending(), 1);
        completion.send(()).unwrap();
        queue.poll(&mut cx, 8);
        assert!(complete.get());
        assert_eq!(queue.pending(), 0);
    }

    /// Child submission during polling progresses without recursively borrowing the queue.
    #[test]
    fn nested_bootstrap_driver_is_polled_without_recursive_table_borrow() {
        let queue = Rc::new(DriverQueue::new(2));
        let (send, mut result) = oneshot::channel();
        let inner = queue.clone();
        queue
            .spawn(Box::pin(async move {
                let (child, receive) = oneshot::channel();
                inner
                    .spawn(Box::pin(async move {
                        child.send(7).unwrap();
                    }))
                    .unwrap();
                let value = receive.await.unwrap();
                let _ = send.send(value);
            }))
            .unwrap();
        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);
        for _ in 0..4 {
            queue.poll(&mut cx, 8);
        }
        assert_eq!(result.try_recv().unwrap(), Some(7));
        assert_eq!(queue.pending(), 0);
    }

    /// Zero capacity disables admission, and polling budgets preserve reservations.
    #[test]
    fn zero_capacity_budget_and_completion_accounting() {
        let disabled = Rc::new(DriverQueue::new(0));
        {
            assert!(matches!(disabled.reserve(), Err(Error::Overloaded)));
            assert_eq!(disabled.pending(), 0);
        }
        let queue = Rc::new(DriverQueue::new(2));
        queue.spawn(Box::pin(async {})).unwrap();
        queue.spawn(Box::pin(async {})).unwrap();
        assert!(matches!(queue.reserve(), Err(Error::Overloaded)));
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        queue.poll(&mut cx, 0);
        assert_eq!(queue.pending(), 2);
        queue.poll(&mut cx, 1);
        assert_eq!(queue.pending(), 1);
        let permit = queue.reserve().unwrap();
        queue.poll(&mut cx, usize::MAX);
        assert_eq!(queue.pending(), 1);
        drop(permit);
        assert_eq!(queue.pending(), 0);
    }

    /// Recursive turns defer children and simulated process loss retains unused permits.
    #[test]
    fn recursive_poll_defers_children_and_crash_preserves_unused_permits() {
        let queue = Rc::new(DriverQueue::new(3));
        let permit = queue.reserve().unwrap();
        let inner = queue.clone();
        queue
            .spawn(Box::pin(async move {
                inner.spawn(Box::pin(std::future::pending())).unwrap();
                let mut cx = Context::from_waker(futures::task::noop_waker_ref());
                inner.poll(&mut cx, 8);
            }))
            .unwrap();
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        queue.poll(&mut cx, 8);
        assert_eq!(queue.pending(), 2);
        queue.abandon();
        assert_eq!(queue.pending(), 1);
        drop(permit);
        assert_eq!(queue.pending(), 0);
    }

    use crate::test_support::WakeCounter as WakeCount;

    /// Runnable ownership follows the latest poll without losing in-poll wakes or force.
    #[test]
    fn runnable_replaces_owner_preserves_in_poll_wake_and_force() {
        let first = Arc::new(WakeCount::default());
        let second = Arc::new(WakeCount::default());
        let w1 = Waker::from(first.clone());
        let w2 = Waker::from(second.clone());
        let runnable = Runnable::new();
        let polls = Cell::new(0);
        let saved = RefCell::new(None);
        let mut work = Box::pin(std::future::poll_fn(|cx| {
            polls.set(polls.get() + 1);
            *saved.borrow_mut() = Some(cx.waker().clone());
            if polls.get() == 1 {
                cx.waker().wake_by_ref();
            }
            Poll::<()>::Pending
        }));
        assert!(
            runnable
                .poll(work.as_mut(), &mut Context::from_waker(&w1), false)
                .is_pending()
        );
        assert_eq!(first.count(), 1);
        assert!(
            runnable
                .poll(work.as_mut(), &mut Context::from_waker(&w2), false)
                .is_pending()
        );
        assert_eq!(polls.get(), 2);
        assert!(
            runnable
                .poll(work.as_mut(), &mut Context::from_waker(&w2), false)
                .is_pending()
        );
        assert_eq!(polls.get(), 2);
        saved.borrow().as_ref().unwrap().wake_by_ref();
        assert_eq!(second.count(), 1);
        assert_eq!(first.count(), 1);
        assert!(
            runnable
                .poll(work.as_mut(), &mut Context::from_waker(&w2), false)
                .is_pending()
        );
        assert!(
            runnable
                .poll(work.as_mut(), &mut Context::from_waker(&w2), true)
                .is_pending()
        );
        assert_eq!(polls.get(), 4);
    }

    /// Woken tasks run in wake order, and a turn polls at most its budget,
    /// so every ready task runs within `ceil(ready / budget)` turns.
    #[test]
    fn tasks_run_in_wake_order_within_bounded_turns() {
        const TASKS: usize = 7;
        let queue = Rc::new(DriverQueue::new(TASKS));
        let order = Rc::new(RefCell::new(Vec::new()));
        let wakers = Rc::new(RefCell::new(vec![None::<Waker>; TASKS]));
        for index in 0..TASKS {
            let order = order.clone();
            let wakers = wakers.clone();
            let mut first = true;
            queue
                .spawn(Box::pin(std::future::poll_fn(move |cx| {
                    if first {
                        first = false;
                        wakers.borrow_mut()[index] = Some(cx.waker().clone());
                        return Poll::Pending;
                    }
                    order.borrow_mut().push(index);
                    Poll::Ready(())
                })))
                .unwrap();
        }
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        queue.poll(&mut cx, TASKS);
        let wake_order = [4, 0, 6, 2, 5, 1, 3];
        for index in wake_order {
            wakers.borrow()[index].as_ref().unwrap().wake_by_ref();
        }
        let budget = 3;
        let mut turns = 0;
        while queue.pending() != 0 {
            let before = order.borrow().len();
            queue.poll(&mut cx, budget);
            assert!(order.borrow().len() - before <= budget);
            turns += 1;
        }
        assert_eq!(turns, TASKS.div_ceil(budget));
        assert_eq!(*order.borrow(), wake_order);
    }

    /// Submission notifies the queue's latest polling owner.
    #[test]
    fn submission_wakes_last_polling_owner() {
        let queue = Rc::new(DriverQueue::new(1));
        let wake = Arc::new(WakeCount::default());
        let waker = Waker::from(wake.clone());
        queue.poll(&mut Context::from_waker(&waker), 0);
        queue.spawn(Box::pin(async {})).unwrap();
        assert_eq!(wake.count(), 1);
    }

    /// Optional task slots retain pending work and dispose of ready work before delivery.
    #[test]
    fn task_slot_retains_pending_and_drops_ready_before_returning_result() {
        /// Controlled future that records destruction independently of its result.
        struct Local {
            ready: Rc<Cell<bool>>,

            dropped: Rc<Cell<bool>>,

            result: Result<usize>,
        }

        impl Future for Local {
            /// Return the fixture's chosen success or failure value.
            type Output = Result<usize>;

            /// Stay pending until the fixture explicitly permits completion.
            fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Self::Output> {
                if self.ready.get() {
                    Poll::Ready(self.result)
                } else {
                    Poll::Pending
                }
            }
        }

        impl Drop for Local {
            /// Record disposal so delivery can verify its ordering.
            fn drop(&mut self) {
                self.dropped.set(true);
            }
        }
        for result in [Ok(7), Err(Error::Io)] {
            let ready = Rc::new(Cell::new(false));
            let dropped = Rc::new(Cell::new(false));
            let mut task = Some(Box::pin(Local {
                ready: ready.clone(),
                dropped: dropped.clone(),
                result,
            }));
            let mut cx = Context::from_waker(Waker::noop());
            assert_eq!(poll_task(&mut task, &mut cx), None);
            assert!(task.is_some());
            assert!(!dropped.get());
            ready.set(true);
            assert_eq!(poll_task(&mut task, &mut cx), Some(result));
            assert!(task.is_none());
            assert!(dropped.get());
            assert_eq!(poll_task(&mut task, &mut cx), None);
        }
    }
}

/// Cooperative scheduling, scope checks, and resource-driving fence regressions.
#[cfg(test)]
mod scheduler_tests {
    use super::*;
    use crate::test_support::WakeCounter;
    use racer_io::cancel::Cancellation;
    use std::{future::Future, pin::pin, rc::Rc};

    /// Shares cancellation and a caller-controlled admission error across polls.
    #[derive(Clone)]
    struct TestScope {
        cancellation: Option<Cancellation>,

        error: Rc<Cell<Option<Error>>>,
    }

    impl Scope for TestScope {
        /// Scheduler fixtures use the runtime's portable failure classifications.
        type Error = Error;

        /// Prefer cancellation over the caller-controlled policy error.
        fn check(&self) -> Result<()> {
            if self
                .cancellation
                .as_ref()
                .is_some_and(Cancellation::is_canceled)
            {
                return Err(Error::Canceled);
            }
            self.error.get().map_or(Ok(()), Err)
        }

        /// Supply notification only for fixtures that enable cancellation.
        fn cancel_token(&self) -> Option<&racer_io::CancelToken> {
            self.cancellation.as_ref().map(|c| c.token())
        }
    }

    /// Cooperative yielding suspends and notifies exactly once.
    #[test]
    fn yield_is_pending_once_and_wakes_once() {
        let count = Arc::new(WakeCounter::default());
        let waker = Waker::from(count.clone());
        let mut cx = Context::from_waker(&waker);
        let mut future = pin!(yield_now());
        assert!(future.as_mut().poll(&mut cx).is_pending());
        assert_eq!(count.count(), 1);
        assert!(future.as_mut().poll(&mut cx).is_ready());
        assert_eq!(count.count(), 1);
    }

    /// Caller policy is checked before invoking work regardless of notification support.
    #[test]
    fn scoped_poll_checks_policy_before_callback_with_or_without_cancellation() {
        for cancellation in [None, Some(Cancellation::new().unwrap())] {
            let scope = TestScope {
                cancellation,
                error: Rc::new(Cell::new(None)),
            };
            let calls = Cell::new(0);
            let mut future = pin!(poll_scoped(&scope, |_| -> Poll<Result<()>> {
                calls.set(calls.get() + 1);
                Poll::Pending
            }));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(future.as_mut().poll(&mut cx).is_pending());
            scope.error.set(Some(Error::DeadlineExceeded));
            assert_eq!(
                future.as_mut().poll(&mut cx),
                Poll::Ready(Err(Error::DeadlineExceeded))
            );
            assert_eq!(calls.get(), 1);
        }
    }

    /// Scoped polling retains a cancellation subscription only for its own lifetime.
    #[test]
    fn scoped_poll_wakes_on_cancel_and_releases_registration_on_drop() {
        let cancellation = Cancellation::new().unwrap();
        let scope = TestScope {
            cancellation: Some(cancellation.clone()),
            error: Rc::new(Cell::new(None)),
        };
        let count = Arc::new(WakeCounter::default());
        let waker = Waker::from(count.clone());
        let mut cx = Context::from_waker(&waker);
        let mut future = Box::pin(poll_scoped(&scope, |_| -> Poll<Result<()>> {
            Poll::Pending
        }));
        assert!(future.as_mut().poll(&mut cx).is_pending());
        cancellation.cancel().unwrap();
        assert_eq!(count.count(), 1);
        assert_eq!(
            future.as_mut().poll(&mut cx),
            Poll::Ready(Err(Error::Canceled))
        );
        drop(future);
        assert_eq!(Arc::strong_count(&count), 2);
    }

    /// Ready results and errors pass through a cancelable scope.
    #[test]
    fn scoped_poll_preserves_ready_results() {
        let cancellation = Cancellation::new().unwrap();
        let scope = TestScope {
            cancellation: Some(cancellation.clone()),
            error: Rc::new(Cell::new(None)),
        };
        assert_eq!(
            futures::executor::block_on(poll_scoped(&scope, |_| Poll::Ready(Ok::<_, Error>(7)))),
            Ok(7)
        );
        assert_eq!(
            futures::executor::block_on(poll_scoped(&scope, |_| Poll::Ready(Err::<(), _>(
                Error::Io
            )))),
            Err(Error::Io)
        );
    }

    /// Busy guards reject reentry and release exclusion on drop.
    #[test]
    fn busy_excludes_reentry_and_releases_on_drop() {
        let flag = Cell::new(false);
        let guard = Busy::try_enter(&flag).unwrap();
        assert!(matches!(Busy::try_enter(&flag), Err(Error::Overloaded)));
        assert!(flag.get());
        drop(guard);
        assert!(!flag.get());
        drop(Busy::try_enter(&flag).unwrap());
    }

    /// Cross-thread notification unparks the thread that created the waker.
    #[test]
    fn thread_waker_targets_creator_from_another_thread() {
        let (send, receive) = std::sync::mpsc::channel();
        let target = thread::spawn(move || {
            send.send(thread_waker(None)).unwrap();
            thread::park_timeout(std::time::Duration::from_secs(2));
            send.send(thread_waker(None)).unwrap();
        });
        let waker = receive
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        waker.wake_by_ref();
        // The second message confirms the target resumed, not the waking thread.
        receive
            .recv_timeout(std::time::Duration::from_secs(1))
            .unwrap();
        target.join().unwrap();
    }
}
