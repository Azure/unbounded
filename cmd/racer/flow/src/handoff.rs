//! Round-robin delivery with structurally retained target admission.

use crate::{Error, Result};
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicUsize, Ordering},
    },
    task::Waker,
};

/// Bounds queued, delivered, and outstanding offered items with reservations.
/// Callbacks execute under the target's lock and must not reenter that target.
pub trait Admission {
    /// Ownership that retains capacity until final admitted work completes.
    type Reservation;

    /// Register for released capacity before attempting reservation.
    fn register(&self, waker: &Waker);

    /// Reserve capacity for one item without waiting.
    fn reserve(&self) -> Result<Self::Reservation>;
}

/// Payload and reservation remain inseparable while queued or freshly popped.
pub struct Admitted<T, R> {
    item: T,

    reservation: R,
}

/// Fixed batch whose occupied entries each retain their target reservation.
type Batch<T, R, const N: usize> = [Option<Admitted<T, R>>; N];

impl<T, R> Admitted<T, R> {
    /// Transfer both owners together to the application's completion owner.
    pub fn into_parts(self) -> (T, R) {
        (self.item, self.reservation)
    }
}

/// One target's installed admission, inbox, and wake registration.
struct Target<A: Admission, T> {
    admission: Option<A>,

    queue: VecDeque<Admitted<T, A::Reservation>>,

    // Sharing the registration avoids raw waker callbacks under the lock.
    waker: Option<Arc<Waker>>,

    closed: bool,
}

/// Shared handoff bounded by admission, not a separate queue-slot limit.
///
/// Each target has its own lock. Every target polls its inbox on each turn,
/// so a single shared lock would serialize all of them with the producer.
pub struct Handoff<K, A: Admission, T> {
    targets: Vec<(K, Mutex<Target<A, T>>)>,

    // Fairness hint only; concurrent producers may race on it.
    cursor: AtomicUsize,
}

/// Capacity reserved on a selected target before constructing its payload.
pub struct Offer<K, A: Admission, T> {
    handoff: Arc<Handoff<K, A, T>>,

    target: usize,

    reservation: A::Reservation,
}

impl<K: Eq + Clone, A: Admission, T> Handoff<K, A, T> {
    /// Create stable target slots; empty target lists simply reject offers.
    /// Repeated keys share one slot, in first-occurrence order.
    pub fn new(keys: &[K]) -> Self {
        let mut targets: Vec<(K, Mutex<Target<A, T>>)> = Vec::new();
        for key in keys {
            if targets.iter().any(|(candidate, _)| candidate == key) {
                continue;
            }
            targets.push((
                key.clone(),
                Mutex::new(Target {
                    admission: None,
                    queue: VecDeque::new(),
                    waker: None,
                    closed: false,
                }),
            ));
        }
        Self {
            targets,
            cursor: AtomicUsize::new(0),
        }
    }

    /// Find a stable target slot without locking it.
    fn slot(&self, key: &K) -> Option<&Mutex<Target<A, T>>> {
        self.targets
            .iter()
            .find(|(candidate, _)| candidate == key)
            .map(|(_, target)| target)
    }

    /// Lock a known target without changing its admission or closed state.
    fn target(&self, key: &K) -> Result<MutexGuard<'_, Target<A, T>>> {
        self.slot(key)
            .ok_or(Error::InvalidInput)?
            .lock()
            .map_err(|_| Error::Unavailable)
    }

    /// Install admission once on a known target that has not closed.
    pub fn install(&self, key: &K, admission: A) -> Result<()> {
        let mut target = self.target(key)?;
        if target.admission.is_some() || target.closed {
            return Err(Error::InvalidInput);
        }
        target.admission = Some(admission);
        Ok(())
    }

    /// Scan open targets fairly and reserve before returning an offer.
    pub fn reserve(self: &Arc<Self>, waker: &Waker) -> Result<Offer<K, A, T>> {
        let count = self.targets.len();
        let cursor = self.cursor.load(Ordering::Relaxed);
        let mut rejection = None;
        for offset in 0..count {
            let index = (cursor + offset) % count;
            let target = self.targets[index]
                .1
                .lock()
                .map_err(|_| Error::Unavailable)?;
            if target.closed {
                continue;
            }
            let Some(admission) = &target.admission else {
                continue;
            };
            admission.register(waker);
            match admission.reserve() {
                Ok(reservation) => {
                    drop(target);
                    self.cursor.store((index + 1) % count, Ordering::Relaxed);
                    return Ok(Offer {
                        handoff: self.clone(),
                        target: index,
                        reservation,
                    });
                }
                Err(Error::Overloaded) => rejection = Some(Error::Overloaded),
                Err(Error::Unavailable) => {
                    rejection.get_or_insert(Error::Unavailable);
                }
                Err(error) => return Err(error),
            }
        }
        Err(rejection.unwrap_or(Error::Overloaded))
    }

    /// Pop at most the caller's budget while retaining each item's admission.
    /// Closed targets reject pops without retaining the caller's waker.
    pub fn pop_batch<const N: usize>(
        &self,
        key: &K,
        waker: &Waker,
        budget: usize,
    ) -> Result<Batch<T, A::Reservation, N>> {
        let slot = self.slot(key).ok_or(Error::InvalidInput)?;
        // Targets poll on every turn with the same waker. Comparing does not
        // run waker callbacks, so skip the clone while it is still registered.
        // Wakers released here drop only after the target unlocks.
        let mut released = None;
        let mut target = slot.lock().map_err(|_| Error::Unavailable)?;
        if !target
            .waker
            .as_ref()
            .is_some_and(|current| current.will_wake(waker))
        {
            drop(target);
            let replacement = Arc::new(waker.clone());
            target = slot.lock().map_err(|_| Error::Unavailable)?;
            released = Some(if target.closed {
                Some(replacement)
            } else {
                target.waker.replace(replacement)
            });
        }
        let result = if target.closed {
            Err(Error::Unavailable)
        } else {
            Ok(std::array::from_fn(|index| {
                if index < budget {
                    target.queue.pop_front()
                } else {
                    None
                }
            }))
        };
        drop(target);
        drop(released);
        result
    }

    /// Close permanently, then drop ownership and wake outside the target lock.
    pub fn close(&self, key: &K) {
        let Some(slot) = self.slot(key) else {
            return;
        };
        let (queued, admission, waker) = {
            let mut target = slot.lock().unwrap_or_else(|e| e.into_inner());
            target.closed = true;
            (
                std::mem::take(&mut target.queue),
                target.admission.take(),
                target.waker.take(),
            )
        };
        drop(queued);
        drop(admission);
        if let Some(waker) = waker {
            waker.wake_by_ref();
        }
    }
}

impl<K, A: Admission, T> Offer<K, A, T> {
    /// Build only on an open target; the envelope retains admission itself.
    /// The closure executes under the target lock and must not reenter it.
    pub fn deliver(self, item: impl FnOnce() -> T) -> Result<()> {
        let mut target = self.handoff.targets[self.target]
            .1
            .lock()
            .map_err(|_| Error::Unavailable)?;
        if target.closed {
            return Err(Error::Unavailable);
        }
        target.queue.push_back(Admitted {
            item: item(),
            reservation: self.reservation,
        });
        let waker = target.waker.clone();
        drop(target);
        if let Some(waker) = waker {
            waker.wake_by_ref();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::{
            Weak,
            atomic::{AtomicUsize, Ordering},
        },
        task::{RawWaker, RawWakerVTable, Wake},
    };

    struct TargetWake {
        handoff: Weak<Handoff<u8, Ready, u8>>,
        blocked: AtomicUsize,
        clones: AtomicUsize,
        drops: AtomicUsize,
        wakes: AtomicUsize,
    }

    impl TargetWake {
        fn reenter(&self) {
            let Some(handoff) = self.handoff.upgrade() else {
                return;
            };
            if let Ok(state) = handoff.targets[0].1.try_lock() {
                drop(state);
                handoff.close(&2);
            } else {
                self.blocked.fetch_add(1, Ordering::SeqCst);
            }
        }

        fn new(handoff: &Arc<Handoff<u8, Ready, u8>>) -> (Arc<Self>, Waker) {
            let state = Arc::new(Self {
                handoff: Arc::downgrade(handoff),
                blocked: AtomicUsize::new(0),
                clones: AtomicUsize::new(0),
                drops: AtomicUsize::new(0),
                wakes: AtomicUsize::new(0),
            });
            // SAFETY: Each raw waker owns one Arc, managed by this vtable.
            let waker = unsafe { Waker::from_raw(Self::raw(state.clone())) };
            (state, waker)
        }

        fn raw(state: Arc<Self>) -> RawWaker {
            RawWaker::new(Arc::into_raw(state).cast(), &Self::VTABLE)
        }

        const VTABLE: RawWakerVTable = RawWakerVTable::new(
            |data| {
                // SAFETY: Borrow the live Arc without consuming the source waker.
                let state =
                    std::mem::ManuallyDrop::new(unsafe { Arc::<Self>::from_raw(data.cast()) });
                state.reenter();
                state.clones.fetch_add(1, Ordering::SeqCst);
                Self::raw(Arc::clone(&state))
            },
            |data| {
                // SAFETY: Wake consumes this raw waker's Arc exactly once.
                let state = unsafe { Arc::<Self>::from_raw(data.cast()) };
                state.reenter();
                state.wakes.fetch_add(1, Ordering::SeqCst);
            },
            |data| {
                // SAFETY: Borrow without consuming the source waker's Arc.
                let state =
                    std::mem::ManuallyDrop::new(unsafe { Arc::<Self>::from_raw(data.cast()) });
                state.reenter();
                state.wakes.fetch_add(1, Ordering::SeqCst);
            },
            |data| {
                // SAFETY: Drop consumes this raw waker's Arc exactly once.
                let state = unsafe { Arc::<Self>::from_raw(data.cast()) };
                state.reenter();
                state.drops.fetch_add(1, Ordering::SeqCst);
            },
        );
    }

    #[test]
    fn target_waker_clone_can_reenter_pop() {
        let handoff = Arc::new(Handoff::new(&[1]));
        let (state, waker) = TargetWake::new(&handoff);
        for _ in 0..2 {
            assert!(handoff.pop_batch::<1>(&1, &waker, 0).unwrap()[0].is_none());
        }
        assert!(state.clones.load(Ordering::SeqCst) > 0);
        assert_eq!(state.blocked.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn target_waker_drop_can_reenter_replacement_and_rejection() {
        let handoff = Arc::new(Handoff::new(&[1]));
        let (state, waker) = TargetWake::new(&handoff);
        handoff.pop_batch::<0>(&1, &waker, 0).unwrap();
        state.blocked.store(0, Ordering::SeqCst);
        handoff.pop_batch::<0>(&1, Waker::noop(), 0).unwrap();
        assert_eq!(state.drops.load(Ordering::SeqCst), 1);
        assert_eq!(state.blocked.load(Ordering::SeqCst), 0);
        handoff.close(&1);
        assert!(matches!(
            handoff.pop_batch::<1>(&1, &waker, 1),
            Err(Error::Unavailable)
        ));
        assert!(matches!(
            handoff.pop_batch::<1>(&2, &waker, 1),
            Err(Error::InvalidInput)
        ));
        assert_eq!(state.blocked.load(Ordering::SeqCst), 0);
        assert!(handoff.target(&1).unwrap().waker.is_none());
    }

    #[test]
    fn target_waker_callbacks_can_reenter_repeated_delivery() {
        let handoff = Arc::new(Handoff::new(&[1]));
        handoff.install(&1, Ready).unwrap();
        let (state, waker) = TargetWake::new(&handoff);
        handoff.pop_batch::<0>(&1, &waker, 0).unwrap();
        state.blocked.store(0, Ordering::SeqCst);
        for item in [7, 8] {
            handoff
                .reserve(Waker::noop())
                .unwrap()
                .deliver(|| item)
                .unwrap();
        }
        assert_eq!(state.wakes.load(Ordering::SeqCst), 2);
        assert_eq!(state.blocked.load(Ordering::SeqCst), 0);
        let items = handoff.pop_batch::<2>(&1, Waker::noop(), 2).unwrap();
        assert_eq!(items.map(|item| item.unwrap().into_parts().0), [7, 8]);
    }

    #[test]
    fn repeated_pop_with_registered_waker_skips_clone() {
        let handoff = Arc::new(Handoff::new(&[1]));
        let (state, waker) = TargetWake::new(&handoff);
        handoff.pop_batch::<0>(&1, &waker, 0).unwrap();
        let clones = state.clones.load(Ordering::SeqCst);
        assert_eq!(clones, 1);
        for _ in 0..3 {
            handoff.pop_batch::<0>(&1, &waker, 0).unwrap();
        }
        assert_eq!(state.clones.load(Ordering::SeqCst), clones);
        assert_eq!(state.drops.load(Ordering::SeqCst), 0);
        handoff.pop_batch::<0>(&1, Waker::noop(), 0).unwrap();
        assert_eq!(state.drops.load(Ordering::SeqCst), 1);
        assert!(
            handoff
                .target(&1)
                .unwrap()
                .waker
                .as_ref()
                .unwrap()
                .will_wake(Waker::noop())
        );
    }

    #[test]
    fn targets_lock_independently() {
        let handoff = Arc::new(Handoff::<_, Ready, u8>::new(&[1, 2]));
        handoff.install(&1, Ready).unwrap();
        handoff.install(&2, Ready).unwrap();
        let held = handoff.target(&1).unwrap();
        handoff.cursor.store(1, Ordering::Relaxed);
        handoff
            .reserve(Waker::noop())
            .unwrap()
            .deliver(|| 9)
            .unwrap();
        let [item] = handoff.pop_batch::<1>(&2, Waker::noop(), 1).unwrap();
        assert_eq!(item.unwrap().into_parts().0, 9);
        drop(held);
        assert_eq!(handoff.cursor.load(Ordering::Relaxed), 0);
    }

    type ClosingHandoff = Handoff<u8, CloseAdmission, CloseDrop>;

    #[derive(Clone)]
    struct CloseDrop {
        handoff: Weak<ClosingHandoff>,
        drops: Arc<AtomicUsize>,
    }

    impl CloseDrop {
        fn reenter(&self) {
            if let Some(handoff) = self.handoff.upgrade() {
                let state = handoff.targets[0]
                    .1
                    .try_lock()
                    .expect("close must unlock before callbacks");
                assert!(state.closed);
                assert!(state.queue.is_empty());
                assert!(state.admission.is_none());
                assert!(state.waker.is_none());
                drop(state);
                handoff.close(&1);
                assert!(matches!(
                    handoff.pop_batch::<1>(&1, Waker::noop(), 1),
                    Err(Error::Unavailable)
                ));
            }
        }
    }

    impl Drop for CloseDrop {
        fn drop(&mut self) {
            self.reenter();
            self.drops.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct CloseAdmission(CloseDrop);

    impl Admission for CloseAdmission {
        type Reservation = CloseDrop;

        fn register(&self, _: &Waker) {}

        fn reserve(&self) -> Result<CloseDrop> {
            Ok(self.0.clone())
        }
    }

    struct CloseWake {
        on_drop: CloseDrop,
        wakes: Arc<AtomicUsize>,
    }

    impl Wake for CloseWake {
        fn wake(self: Arc<Self>) {
            self.on_drop.reenter();
            self.wakes.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn close_releases_admission_and_queue_outside_lock() {
        for queued in [0, 2] {
            let handoff = Arc::new(ClosingHandoff::new(&[1]));
            let drops = Arc::new(AtomicUsize::new(0));
            handoff
                .install(
                    &1,
                    CloseAdmission(CloseDrop {
                        handoff: Arc::downgrade(&handoff),
                        drops: drops.clone(),
                    }),
                )
                .unwrap();
            for _ in 0..queued {
                handoff
                    .reserve(Waker::noop())
                    .unwrap()
                    .deliver(|| CloseDrop {
                        handoff: Arc::downgrade(&handoff),
                        drops: drops.clone(),
                    })
                    .unwrap();
            }
            handoff.close(&1);
            assert_eq!(drops.load(Ordering::SeqCst), 1 + 2 * queued);
            handoff.close(&1);
            handoff.close(&2);
            assert_eq!(drops.load(Ordering::SeqCst), 1 + 2 * queued);
            assert!(handoff.target(&1).unwrap().admission.is_none());
        }
    }

    #[test]
    fn close_wakes_and_releases_waiter_outside_lock() {
        let handoff = Arc::new(ClosingHandoff::new(&[1]));
        let drops = Arc::new(AtomicUsize::new(0));
        let wakes = Arc::new(AtomicUsize::new(0));
        let waker = Waker::from(Arc::new(CloseWake {
            on_drop: CloseDrop {
                handoff: Arc::downgrade(&handoff),
                drops: drops.clone(),
            },
            wakes: wakes.clone(),
        }));
        assert!(handoff.pop_batch::<1>(&1, &waker, 1).unwrap()[0].is_none());
        drop(waker);
        handoff.close(&2);
        assert_eq!(wakes.load(Ordering::SeqCst), 0);
        handoff.close(&1);
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        handoff.close(&1);
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
        assert!(handoff.target(&1).unwrap().waker.is_none());
    }

    #[test]
    fn close_rejects_pop_without_retaining_new_waiter() {
        let handoff = Handoff::<_, Ready, ()>::new(&[1, 2]);
        handoff.install(&1, Ready).unwrap();
        for key in [1, 2] {
            handoff.close(&key);
            for budget in [0, 1, usize::MAX] {
                assert!(matches!(
                    handoff.pop_batch::<1>(&key, Waker::noop(), budget),
                    Err(Error::Unavailable)
                ));
                assert!(matches!(
                    handoff.pop_batch::<0>(&key, Waker::noop(), budget),
                    Err(Error::Unavailable)
                ));
                assert!(handoff.target(&key).unwrap().waker.is_none());
            }
            assert_eq!(handoff.install(&key, Ready), Err(Error::InvalidInput));
        }
        assert!(matches!(
            handoff.pop_batch::<1>(&3, Waker::noop(), 1),
            Err(Error::InvalidInput)
        ));
    }

    struct Ready;

    impl Admission for Ready {
        type Reservation = ();

        fn register(&self, _: &Waker) {}

        fn reserve(&self) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn handoff_constructor_keeps_first_unique_targets() {
        let cases: &[(&[u8], &[u8])] = &[
            (&[], &[]),
            (&[1], &[1]),
            (&[1, 1, 1], &[1]),
            (&[3, 1, 3, 2, 1, 3], &[3, 1, 2]),
        ];
        for &(keys, expected) in cases {
            let handoff = Arc::new(Handoff::<_, Ready, u8>::new(keys));
            assert_eq!(
                handoff
                    .targets
                    .iter()
                    .map(|(key, _)| *key)
                    .collect::<Vec<_>>(),
                expected
            );
            for key in expected {
                handoff.install(key, Ready).unwrap();
                assert_eq!(handoff.install(key, Ready), Err(Error::InvalidInput));
            }
            for _ in 0..2 {
                for key in expected {
                    handoff
                        .reserve(Waker::noop())
                        .unwrap()
                        .deliver(|| *key)
                        .unwrap();
                    let [item] = handoff.pop_batch::<1>(key, Waker::noop(), 1).unwrap();
                    assert_eq!(item.unwrap().into_parts(), (*key, ()));
                }
            }
            for key in expected {
                handoff.close(key);
                assert_eq!(handoff.install(key, Ready), Err(Error::InvalidInput));
            }
            assert!(matches!(
                handoff.reserve(Waker::noop()),
                Err(Error::Overloaded)
            ));
        }
    }
}
