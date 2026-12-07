//! Cross-thread queues: a lock-free bounded SPSC ring ([`spsc`]), bounded
//! owned command handoffs ([`command`]), and the shared job thread ([`job`]).
pub mod command;
pub mod job;
pub mod offload;
pub mod spsc;

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    /// Counts owned and borrowed wakes across threads.
    #[derive(Default)]
    pub(crate) struct WakeCounter(AtomicUsize);

    impl WakeCounter {
        /// Wakes observed so far.
        pub(crate) fn count(&self) -> usize {
            self.0.load(Ordering::SeqCst)
        }
    }

    impl std::task::Wake for WakeCounter {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
}
