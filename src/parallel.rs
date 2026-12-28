//! Runs jobs on the thread pool and returns their results in the order in which
//! the jobs were started.

use std::collections::VecDeque;
use std::io;
use std::sync::mpsc::{self, Receiver, TryRecvError};

/// How much memory the threads that compress one archive may use together.
#[cfg(feature = "zstd")]
const MEMORY_BUDGET: u64 = 2 << 30;

/// How many threads to use when each of them needs this much memory.
#[cfg(feature = "zstd")]
pub(crate) fn threads_within_budget(memory_per_thread: u64) -> u32 {
    let affordable = u32::try_from(MEMORY_BUDGET / memory_per_thread.max(1)).unwrap_or(u32::MAX);
    let available = u32::try_from(rayon::current_num_threads()).unwrap_or(u32::MAX);
    available.min(affordable).max(1)
}

/// Jobs that are running, or finished and waiting for their turn.
///
/// The jobs hold their input and output in memory, so what they may cost in
/// total is limited.  Callers check [`Self::has_room`] before they start a job,
/// and take results with [`Self::next`] until there is room.
pub(crate) struct OrderedJobs<T> {
    started: VecDeque<(u64, Receiver<T>)>,
    cost: u64,
    limit: u64,
}

impl<T: Send + 'static> OrderedJobs<T> {
    /// `limit` is in whatever unit the caller uses for the cost of a job.
    pub(crate) fn new(limit: u64) -> Self {
        Self {
            started: VecDeque::new(),
            cost: 0,
            limit,
        }
    }

    /// Whether a job of this cost fits.  A single job always does.
    pub(crate) fn has_room(&self, cost: u64) -> bool {
        self.started.is_empty() || self.cost.saturating_add(cost) <= self.limit
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.started.is_empty()
    }

    pub(crate) fn start(&mut self, cost: u64, job: impl FnOnce() -> T + Send + 'static) {
        let (sender, receiver) = mpsc::sync_channel(1);
        rayon::spawn(move || {
            // Fails when the caller has given up, and then nobody needs the result.
            let _ = sender.send(job());
        });
        self.started.push_back((cost, receiver));
        self.cost = self.cost.saturating_add(cost);
    }

    /// Wait for the result of the oldest job.  Returns `None` when there is none.
    pub(crate) fn next(&mut self) -> io::Result<Option<T>> {
        let Some((cost, receiver)) = self.started.pop_front() else {
            return Ok(None);
        };
        self.cost = self.cost.saturating_sub(cost);
        wait(&receiver)
            .map(Some)
            .ok_or_else(|| io::Error::other("a worker thread stopped unexpectedly"))
    }
}

/// Receive a value, or `None` if the job ended without sending one.
///
/// A caller that is itself on a thread of the pool must not block it, because
/// the job may be waiting for that very thread.
fn wait<T>(receiver: &Receiver<T>) -> Option<T> {
    loop {
        match receiver.try_recv() {
            Ok(value) => return Some(value),
            Err(TryRecvError::Disconnected) => return None,
            Err(TryRecvError::Empty) => match rayon::yield_now() {
                Some(rayon::Yield::Executed) => {}
                Some(rayon::Yield::Idle) => std::thread::yield_now(),
                None => return receiver.recv().ok(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::OrderedJobs;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn results(jobs: &mut OrderedJobs<u64>) -> std::io::Result<Vec<u64>> {
        std::iter::from_fn(|| jobs.next().transpose()).collect()
    }

    #[test]
    fn results_come_in_the_order_of_the_starts() -> TestResult {
        let mut jobs = OrderedJobs::new(u64::MAX);
        for i in 0..8 {
            jobs.start(1, move || {
                std::thread::sleep(Duration::from_millis(8 - i));
                i
            });
        }
        assert_eq!(results(&mut jobs)?, [0, 1, 2, 3, 4, 5, 6, 7]);
        assert!(jobs.is_empty());
        Ok(())
    }

    #[test]
    fn room_depends_on_the_cost_of_unfinished_business() -> TestResult {
        let mut jobs = OrderedJobs::new(10);
        assert!(jobs.has_room(11), "a job that is too large must run alone");
        jobs.start(6, || 0);
        assert!(jobs.has_room(4));
        assert!(!jobs.has_room(5));
        jobs.next()?;
        assert!(jobs.has_room(5));
        Ok(())
    }

    #[test]
    fn waiting_on_the_only_thread_of_the_pool_does_not_deadlock() -> TestResult {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(1).build()?;
        let sum = pool.install(|| {
            let mut jobs = OrderedJobs::new(u64::MAX);
            for i in 0..4 {
                jobs.start(1, move || i);
            }
            results(&mut jobs).map(|r| r.iter().sum::<u64>())
        })?;
        assert_eq!(sum, 6);
        Ok(())
    }
}
