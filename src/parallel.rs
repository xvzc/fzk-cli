//! Runs work on all CPU cores.

use std::num::NonZero;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;

use crate::error::Result;

/// Bounds the results that wait for `sink`, so fast workers cannot fill memory.
const CHANNEL_CAPACITY: usize = 1024;

/// Runs `f` on worker threads and `sink` on the calling thread, in no fixed order. An error
/// from `sink` stops the workers and is returned.
pub fn for_each<T: Sync, R: Send>(
    items: &[T],
    f: impl Fn(&T) -> R + Sync,
    sink: impl FnMut(R) -> Result<()>,
) -> Result<()> {
    let cores = thread::available_parallelism().map_or(1, NonZero::get);
    let next_index = AtomicUsize::new(0);
    thread::scope(|scope| {
        let (sender, receiver) = mpsc::sync_channel(CHANNEL_CAPACITY);
        for _ in 0..worker_count(cores, items.len()) {
            let sender = sender.clone();
            let (next_index, f) = (&next_index, &f);
            scope.spawn(move || {
                while let Some(item) = items.get(next_index.fetch_add(1, Ordering::Relaxed)) {
                    // Fails only when the receiver is gone, which means `sink` stopped.
                    if sender.send(f(item)).is_err() {
                        break;
                    }
                }
            });
        }
        // The receiver ends only when every sender is dropped.
        drop(sender);
        // `into_iter` takes the receiver, so it is dropped as soon as `sink` fails. That
        // releases blocked workers before the scope joins them.
        receiver.into_iter().try_for_each(sink)
    })
}

fn worker_count(cores: usize, items: usize) -> usize {
    cores.min(items)
}

#[cfg(test)]
mod tests {
    use std::panic::{self, AssertUnwindSafe};
    use std::time::Duration;

    use super::*;
    use crate::error::Error;

    const MANY: usize = 100 * CHANNEL_CAPACITY;

    /// Fails the test instead of hanging it when `run` does not finish.
    fn finish_in_time<R: Send + 'static>(run: impl FnOnce() -> R + Send + 'static) -> R {
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || sender.send(panic::catch_unwind(AssertUnwindSafe(run))));
        receiver
            .recv_timeout(Duration::from_secs(30))
            .expect("for_each hangs")
            .unwrap_or_else(|payload| panic::resume_unwind(payload))
    }

    #[test]
    fn every_item_reaches_the_sink_once() {
        let items: Vec<usize> = (0..MANY).collect();
        let mut results = Vec::new();
        for_each(
            &items,
            |item| item * 2,
            |result| {
                results.push(result);
                Ok(())
            },
        )
        .unwrap();
        results.sort_unstable();
        assert_eq!(results, (0..MANY).map(|i| i * 2).collect::<Vec<_>>());
    }

    #[test]
    fn f_runs_on_workers_and_sink_on_the_caller() {
        let caller = thread::current().id();
        for_each(
            &[1, 2, 3],
            |_| thread::current().id(),
            |worker| {
                assert_ne!(worker, caller);
                assert_eq!(thread::current().id(), caller);
                Ok(())
            },
        )
        .unwrap();
    }

    #[test]
    fn empty_input_calls_nothing() {
        for_each(
            &[] as &[u8],
            |_| panic!("f must not run"),
            |()| panic!("sink must not run"),
        )
        .unwrap();
    }

    #[test]
    fn workers_never_outnumber_items() {
        assert_eq!(worker_count(8, 0), 0);
        assert_eq!(worker_count(8, 3), 3);
        assert_eq!(worker_count(8, 100), 8);
    }

    #[test]
    fn sink_error_is_returned_and_stops_the_workers() {
        let calls = finish_in_time(|| {
            let items = vec![(); MANY];
            let calls = AtomicUsize::new(0);
            let mut received = 0;
            let result = for_each(
                &items,
                |()| {
                    calls.fetch_add(1, Ordering::Relaxed);
                },
                |()| {
                    received += 1;
                    Err(Error::Index("sink failed".to_string()))
                },
            );
            assert_eq!(result.unwrap_err().to_string(), "sink failed");
            assert_eq!(received, 1);
            calls.into_inner()
        });
        // One result was received, the channel holds the rest, and each worker can have
        // one more that it fails to send.
        let cores = thread::available_parallelism().map_or(1, NonZero::get);
        assert!(calls <= 1 + CHANNEL_CAPACITY + cores, "{calls} calls");
    }

    #[test]
    #[should_panic(expected = "a scoped thread panicked")]
    fn panic_in_one_worker_propagates() {
        finish_in_time(|| {
            let items: Vec<usize> = (0..MANY).collect();
            for_each(&items, |&item| assert_ne!(item, 10), |()| Ok(()))
        })
        .unwrap();
    }

    #[test]
    #[should_panic(expected = "a scoped thread panicked")]
    fn panic_in_every_worker_propagates() {
        finish_in_time(|| {
            let items = vec![(); MANY];
            for_each(&items, |()| panic!("every item fails"), |()| Ok(()))
        })
        .unwrap();
    }

    #[test]
    #[should_panic(expected = "sink panics")]
    fn panic_in_sink_propagates() {
        finish_in_time(|| {
            let items = vec![(); MANY];
            for_each(&items, |()| (), |()| panic!("sink panics"))
        })
        .unwrap();
    }
}
