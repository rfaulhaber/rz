//! Runs jobs on the thread pool and returns their results in the order in which
//! the jobs were started.

use std::collections::VecDeque;
use std::io;
use std::num::NonZeroU64;
use std::sync::mpsc::{self, Receiver, TryRecvError};

use lzma_rust2::LzmaOptions;

/// How much memory the threads that compress one archive may use together.
const MEMORY_BUDGET: u64 = 2 << 30;

/// How many threads to use when each of them needs this much memory.
pub(crate) fn threads_within_budget(memory_per_thread: u64) -> u32 {
    let affordable = u32::try_from(MEMORY_BUDGET / memory_per_thread.max(1)).unwrap_or(u32::MAX);
    let available = u32::try_from(rayon::current_num_threads()).unwrap_or(u32::MAX);
    available.min(affordable).max(1)
}

/// How much data LZMA compresses at a time, by level: three times the size of the
/// dictionary, which is also what `xz` uses.  Smaller blocks compress worse,
/// because each one starts with an empty dictionary.
pub(crate) fn lzma_block_size(level: u32) -> NonZeroU64 {
    let dictionary = LzmaOptions::with_preset(level).dict_size;
    NonZeroU64::new(u64::from(dictionary) * 3).map_or(MIN_LZMA_BLOCK, |size| size.max(MIN_LZMA_BLOCK))
}

const MIN_LZMA_BLOCK: NonZeroU64 = NonZeroU64::MIN.saturating_add(1024 * 1024 - 1);

/// How many LZMA blocks to compress at the same time, by level.
pub(crate) fn lzma_threads(level: u32) -> u32 {
    let encoder = u64::from(LzmaOptions::with_preset(level).get_memory_usage()) * 1024;
    // The block itself and its result, at worst.
    threads_within_budget(encoder + 2 * lzma_block_size(level).get())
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

    use super::{OrderedJobs, lzma_block_size, lzma_threads, threads_within_budget};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn results(jobs: &mut OrderedJobs<u64>) -> std::io::Result<Vec<u64>> {
        std::iter::from_fn(|| jobs.next().transpose()).collect()
    }

    #[test]
    fn threads_are_limited_by_memory_but_never_zero() -> TestResult {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(16).build()?;
        pool.install(|| {
            assert_eq!(threads_within_budget(1), 16);
            assert_eq!(threads_within_budget(512 << 20), 4);
            assert_eq!(threads_within_budget(u64::MAX), 1);
            assert!(lzma_threads(9) < lzma_threads(6));
        });
        Ok(())
    }

    #[test]
    fn lzma_blocks_are_the_size_that_xz_uses() {
        let sizes = [0, 1, 6, 9].map(|level| lzma_block_size(level).get() >> 20);
        assert_eq!(sizes, [1, 3, 24, 192]);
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
