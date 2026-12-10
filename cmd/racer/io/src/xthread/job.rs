//! The process's one long-lived job thread for blocking work that must not
//! run on a lane, such as checkpoint encoding.
//!
//! The thread starts on first use, runs jobs one at a time in submission
//! order, and is counted in the thread plan as [`THREADS`]. It is not pinned.

use std::sync::{
    Mutex, OnceLock, PoisonError,
    mpsc::{self, Sender},
};

/// Threads this module may start; the thread plan reserves them.
pub const THREADS: usize = 1;

/// Name of the job thread.
pub const NAME: &str = "racer-jobs";

/// A unit of blocking work.
pub type Job = Box<dyn FnOnce() + Send + 'static>;

static QUEUE: OnceLock<Mutex<Option<Sender<Job>>>> = OnceLock::new();

fn start() -> Option<Sender<Job>> {
    let (sender, receiver) = mpsc::channel::<Job>();
    std::thread::Builder::new()
        .name(NAME.into())
        .spawn(move || {
            while let Ok(job) = receiver.recv() {
                job();
            }
        })
        .ok()
        .map(|_| sender)
}

/// Queue `job` on the job thread, or return it when the thread cannot be
/// started so the caller can run it inline.
pub fn submit(job: Job) -> Result<(), Job> {
    let queue = QUEUE.get_or_init(|| Mutex::new(None));
    let mut queue = queue.lock().unwrap_or_else(PoisonError::into_inner);
    if queue.is_none() {
        *queue = start();
    }
    let Some(sender) = queue.as_ref() else {
        return Err(job);
    };
    match sender.send(job) {
        Ok(()) => Ok(()),
        Err(mpsc::SendError(job)) => {
            *queue = None;
            Err(job)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jobs_run_in_order_on_one_named_thread() {
        let (sender, receiver) = mpsc::channel();
        for index in 0..8 {
            let sender = sender.clone();
            submit(Box::new(move || {
                let name = std::thread::current().name().map(String::from);
                sender
                    .send((index, name, std::thread::current().id()))
                    .unwrap();
            }))
            .unwrap_or_else(|_| panic!("job thread did not start"));
        }
        let results: Vec<_> = (0..8).map(|_| receiver.recv().unwrap()).collect();
        assert!(results.iter().map(|r| r.0).eq(0..8));
        assert!(results.iter().all(|r| r.1.as_deref() == Some(NAME)));
        assert!(results.iter().all(|r| r.2 == results[0].2));
        assert_ne!(results[0].2, std::thread::current().id());
    }
}
