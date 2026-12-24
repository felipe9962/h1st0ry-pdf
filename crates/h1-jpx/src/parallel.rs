//! Spreading independent jobs over a few threads.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

/// More threads than this gain little on one image.
const MAX_THREADS: usize = 8;

pub(crate) fn available_threads() -> usize {
    thread::available_parallelism().map_or(1, |n| n.get().min(MAX_THREADS))
}

/// Call `job(state, i)` for each `i` in `0..count`, on the calling thread and up to `threads - 1`
/// others, each with its own `state`. Threads that cannot be started are done without.
pub(crate) fn for_each<S>(
    count: usize,
    threads: usize,
    new_state: impl Fn() -> S + Sync,
    job: impl Fn(&mut S, usize) + Sync,
) {
    let next = AtomicUsize::new(0);
    let work = || {
        let mut state = new_state();
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            if i >= count {
                break;
            }
            job(&mut state, i);
        }
    };
    thread::scope(|scope| {
        for _ in 1..threads.min(count) {
            if thread::Builder::new().spawn_scoped(scope, work).is_err() {
                break;
            }
        }
        work();
    });
}
