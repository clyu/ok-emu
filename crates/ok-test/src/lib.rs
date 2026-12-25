//! What the tests of several crates share: a dev-dependency only.

use std::num::NonZero;
use std::panic::resume_unwind;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

/// `f` of every item, in the items' order, run on a thread per hardware thread: for the tests
/// that go through ROMs or seeds which do not depend on each other, each of which would
/// otherwise keep one thread busy long after the other tests have ended. When `f` panics, so
/// does this, once the items being run are done; no others are started.
pub fn each<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    /// Leaves no items to start when its thread panics.
    struct StopOnPanic<'a>(&'a AtomicUsize, usize);
    impl Drop for StopOnPanic<'_> {
        fn drop(&mut self) {
            if thread::panicking() {
                self.0.store(self.1, Ordering::Relaxed);
            }
        }
    }

    let next = AtomicUsize::new(0);
    let work = || {
        let _stop = StopOnPanic(&next, items.len());
        let mut done = Vec::new();
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            let Some(item) = items.get(i) else { return done };
            done.push((i, f(item)));
        }
    };
    let threads = thread::available_parallelism().map_or(1, NonZero::get).min(items.len());
    let mut results = thread::scope(|scope| {
        let workers: Vec<_> = (0..threads).map(|_| scope.spawn(work)).collect();
        let ended: Vec<_> = workers.into_iter().map(|w| w.join()).collect();
        ended.into_iter().flat_map(|r| r.unwrap_or_else(|panic| resume_unwind(panic))).collect::<Vec<_>>()
    });
    results.sort_by_key(|&(i, _)| i);
    results.into_iter().map(|(_, r)| r).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn results_come_in_the_items_order() {
        let items: Vec<u64> = (0..100).collect();
        let doubled = each(&items, |&n| {
            thread::sleep(std::time::Duration::from_micros((100 - n) * 10));
            2 * n
        });
        assert_eq!(doubled, items.iter().map(|n| 2 * n).collect::<Vec<_>>());
        assert_eq!(each(&[], |&n: &u64| n), []);
    }

    #[test]
    fn a_panic_reaches_the_caller_and_starts_no_more_items() {
        let ran = AtomicUsize::new(0);
        let items: Vec<usize> = (0..10_000).collect();
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            each(&items, |&n| {
                ran.fetch_add(1, Ordering::Relaxed);
                thread::sleep(std::time::Duration::from_micros(100));
                assert!(n != 5, "item {n} fails");
            });
        }));
        let message = caught.unwrap_err().downcast::<String>().unwrap();
        assert_eq!(*message, "item 5 fails");
        assert!(ran.into_inner() < 5_000);
    }
}
