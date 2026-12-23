//! Runs work on all CPU cores.

use std::num::NonZero;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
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
    let next_index = AtomicUsize::new(0);
    thread::scope(|scope| {
        let (sender, receiver) = mpsc::sync_channel(CHANNEL_CAPACITY);
        for _ in 0..worker_count(cores(), items.len()) {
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

fn cores() -> usize {
    thread::available_parallelism().map_or(1, NonZero::get)
}

/// Runs `first` and every job added to it through `Worker::add` on worker threads, and `sink`
/// on the calling thread with everything that the jobs send, both in no fixed order. An
/// error from `run` or `sink` stops the workers and is returned.
pub fn run_jobs<J: Send, R: Send>(
    first: J,
    run: impl Fn(J, &Worker<J, R>) -> Result<()> + Sync,
    mut sink: impl FnMut(R) -> Result<()>,
) -> Result<()> {
    let queue = Queue::new(first);
    thread::scope(|scope| {
        let (sender, receiver) = mpsc::sync_channel(CHANNEL_CAPACITY);
        for _ in 0..cores() {
            let worker = Worker {
                queue: &queue,
                sender: sender.clone(),
            };
            let run = &run;
            scope.spawn(move || {
                while let Some((job, _running)) = worker.queue.take() {
                    if let Err(error) = run(job, &worker) {
                        worker.queue.stop();
                        // Fails only when `sink` has failed, and then that error is returned.
                        let _ = worker.sender.send(Err(error));
                    }
                }
            });
        }
        // As in `for_each`, for the same reasons.
        drop(sender);
        receiver.into_iter().try_for_each(|result| sink(result?))
    })
}

/// What a job of `run_jobs` can use.
pub struct Worker<'a, J, R> {
    queue: &'a Queue<J>,
    sender: SyncSender<Result<R>>,
}

impl<J, R> Worker<'_, J, R> {
    pub fn add(&self, job: J) {
        self.queue.lock().waiting.push(job);
        self.queue.changed.notify_one();
    }

    /// Gives `result` to the sink. `false` when the sink has failed, and the job should end.
    #[must_use]
    pub fn send(&self, result: R) -> bool {
        let is_sent = self.sender.send(Ok(result)).is_ok();
        if !is_sent {
            self.queue.stop();
        }
        is_sent
    }
}

struct Queue<J> {
    state: Mutex<State<J>>,
    changed: Condvar,
}

struct State<J> {
    /// Taken from the end, so that a walk goes deep first and keeps few jobs waiting.
    waiting: Vec<J>,
    /// Running jobs can still add jobs.
    running: usize,
    is_stopped: bool,
}

impl<J> Queue<J> {
    fn new(first: J) -> Queue<J> {
        Queue {
            state: Mutex::new(State {
                waiting: vec![first],
                running: 0,
                is_stopped: false,
            }),
            changed: Condvar::new(),
        }
    }

    /// No code panics while it holds the lock, so a poisoned state is still valid.
    fn lock(&self) -> MutexGuard<'_, State<J>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits for a job. `None` when no job is left and none can be added.
    fn take(&self) -> Option<(J, Running<'_, J>)> {
        let mut state = self
            .changed
            .wait_while(self.lock(), |state| {
                !state.is_stopped && state.waiting.is_empty() && state.running > 0
            })
            .unwrap_or_else(PoisonError::into_inner);
        if state.is_stopped {
            return None;
        }
        let job = state.waiting.pop()?;
        state.running += 1;
        Some((job, Running(self)))
    }

    fn stop(&self) {
        self.lock().is_stopped = true;
        self.changed.notify_all();
    }
}

/// Counts a job as running until it is dropped, also when the job panics. Otherwise the
/// other workers would wait forever.
struct Running<'a, J>(&'a Queue<J>);

impl<J> Drop for Running<'_, J> {
    fn drop(&mut self) {
        if thread::panicking() {
            self.0.stop();
        }
        let mut state = self.0.lock();
        state.running -= 1;
        if state.running == 0 && state.waiting.is_empty() {
            self.0.changed.notify_all();
        }
    }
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
            .expect("the workers hang")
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

    // Jobs that add jobs

    /// A job sends its number and adds two jobs, until there are `count` numbers from 1.
    fn send_and_branch(number: usize, count: usize, worker: &Worker<usize, usize>) {
        for child in [2 * number, 2 * number + 1] {
            if child <= count {
                worker.add(child);
            }
        }
        let _ = worker.send(number);
    }

    fn failure(text: &str) -> Error {
        Error::Index(text.to_string())
    }

    #[test]
    fn results_of_all_added_jobs_reach_the_sink_once() {
        for count in [1, 2, 3, MANY] {
            let mut results = finish_in_time(move || {
                let caller = thread::current().id();
                let mut results = Vec::new();
                run_jobs(
                    1,
                    |number, worker| {
                        assert_ne!(thread::current().id(), caller);
                        send_and_branch(number, count, worker);
                        Ok(())
                    },
                    |number| {
                        assert_eq!(thread::current().id(), caller);
                        results.push(number);
                        Ok(())
                    },
                )
                .unwrap();
                results
            });
            results.sort_unstable();
            assert_eq!(results, (1..=count).collect::<Vec<_>>());
        }
    }

    #[test]
    fn idle_workers_wait_for_a_job_that_a_slow_one_adds() {
        let added = finish_in_time(|| {
            let mut added = Vec::new();
            run_jobs(
                0,
                |number, worker| {
                    thread::sleep(Duration::from_millis(20));
                    if number < 5 {
                        worker.add(number + 1);
                    } else {
                        let _ = worker.send(number);
                    }
                    Ok(())
                },
                |number| {
                    added.push(number);
                    Ok(())
                },
            )
            .unwrap();
            added
        });
        assert_eq!(added, [5]);
    }

    #[test]
    fn job_error_is_returned_and_stops_the_workers() {
        let error = finish_in_time(|| {
            // Every job adds another one, so only the error can end this.
            run_jobs(
                1,
                |number, worker| {
                    worker.add(number + 1);
                    let _ = worker.send(number);
                    if number == MANY {
                        return Err(failure("job failed"));
                    }
                    Ok(())
                },
                |_| Ok(()),
            )
            .unwrap_err()
        });
        assert_eq!(error.to_string(), "job failed");
    }

    #[test]
    fn sink_error_stops_jobs_that_add_jobs() {
        let error = finish_in_time(|| {
            let mut received = 0;
            let result = run_jobs(
                1,
                |number, worker| {
                    worker.add(number + 1);
                    let _ = worker.send(number);
                    Ok(())
                },
                |_| {
                    received += 1;
                    Err(failure("sink failed"))
                },
            );
            assert_eq!(received, 1);
            result.unwrap_err()
        });
        assert_eq!(error.to_string(), "sink failed");
    }

    #[test]
    #[should_panic(expected = "a scoped thread panicked")]
    fn panic_in_one_job_propagates() {
        finish_in_time(|| {
            run_jobs(
                1,
                |number, worker| {
                    assert_ne!(number, 10);
                    send_and_branch(number, MANY, worker);
                    Ok(())
                },
                |_| Ok(()),
            )
        })
        .unwrap();
    }

    #[test]
    #[should_panic(expected = "sink panics")]
    fn panic_in_the_sink_of_jobs_propagates() {
        finish_in_time(|| {
            run_jobs(
                1,
                |number, worker| {
                    worker.add(number + 1);
                    let _ = worker.send(number);
                    Ok(())
                },
                |_| panic!("sink panics"),
            )
        })
        .unwrap();
    }
}
