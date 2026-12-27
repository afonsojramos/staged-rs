//! Bounded work-stealing thread pool for parallel internal tasks in `staged-core`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

/// Default upper bound on concurrent helper threads (keeps Git subprocess fan-out bounded).
pub(crate) const DEFAULT_MAX_WORKERS: usize = 8;

/// Join a scoped thread, forwarding its panic to the caller.
pub(crate) fn join_scoped<T>(handle: thread::ScopedJoinHandle<'_, T>) -> T {
    handle
        .join()
        .unwrap_or_else(|payload| std::panic::resume_unwind(payload))
}

/// Apply `work` to every item in `items` with up to `max_workers` threads, preserving input order.
pub(crate) fn map<T: Sync, R: Send>(
    items: &[T],
    max_workers: usize,
    work: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    map_indexed(items, max_workers, |_, item| work(item))
}

/// Apply `work(index, item)` to every item in `items` with up to `max_workers` threads,
/// preserving input order without lockstep batching or per-item locks.
pub(crate) fn map_indexed<T: Sync, R: Send>(
    items: &[T],
    max_workers: usize,
    work: impl Fn(usize, &T) -> R + Sync,
) -> Vec<R> {
    if items.is_empty() {
        return Vec::new();
    }
    let workers = thread::available_parallelism()
        .map_or(4, std::num::NonZeroUsize::get)
        .min(max_workers)
        .min(items.len())
        .max(1);
    if workers == 1 {
        return items
            .iter()
            .enumerate()
            .map(|(idx, item)| work(idx, item))
            .collect();
    }

    let next = AtomicUsize::new(0);
    let run = || {
        let mut done = Vec::new();
        loop {
            let idx = next.fetch_add(1, Ordering::Relaxed);
            let Some(item) = items.get(idx) else {
                return done;
            };
            done.push((idx, work(idx, item)));
        }
    };

    let mut results = thread::scope(|scope| {
        let others: Vec<_> = (1..workers).map(|_| scope.spawn(run)).collect();
        let mut results = run();
        results.extend(others.into_iter().flat_map(join_scoped));
        results
    });
    results.sort_by_key(|(idx, _)| *idx);
    results.into_iter().map(|(_, res)| res).collect()
}
