//! Threads that answer the requests a mount's session thread should not
//! wait for.

use std::collections::VecDeque;
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::thread::{self, Builder, JoinHandle, Thread};

use parking_lot::{Mutex, MutexGuard};

type Job = Box<dyn FnOnce() + Send>;

/// A fixed number of threads that run jobs in the order given, as many at
/// once as there are threads. Dropping it finishes every job it was given:
/// a mount that ends has landed the saves it was sent.
pub(super) struct Workers {
    waiting: Arc<Mutex<Waiting>>,
    threads: Vec<JoinHandle<()>>,
}

#[derive(Default)]
struct Waiting {
    jobs: VecDeque<Job>,
    /// The threads with nothing to do. The last to run a job is the first
    /// to get the next, so jobs that come one at a time are all run by one
    /// thread, which has what they need at hand.
    idle: Vec<Thread>,
    ended: bool,
}

impl Workers {
    pub(super) fn start(name: &str, count: usize) -> io::Result<Workers> {
        let mut workers = Workers {
            waiting: Arc::default(),
            threads: Vec::with_capacity(count),
        };
        for _ in 0..count {
            let waiting = Arc::clone(&workers.waiting);
            let thread = Builder::new().name(name.to_string());
            workers.threads.push(thread.spawn(move || work(&waiting))?);
        }
        Ok(workers)
    }

    /// Run `job` on one of the threads.
    pub(super) fn run(&self, job: impl FnOnce() + Send + 'static) {
        let mut waiting = self.waiting.lock();
        waiting.jobs.push_back(Box::new(job));
        let idle = waiting.idle.pop();
        drop(waiting);
        if let Some(thread) = idle {
            thread.unpark();
        }
    }
}

/// Run jobs until none can come. A job that panics ends only itself.
fn work(waiting: &Mutex<Waiting>) {
    let me = thread::current();
    let mut line = waiting.lock();
    loop {
        if let Some(job) = line.jobs.pop_front() {
            MutexGuard::unlocked(&mut line, || {
                if catch_unwind(AssertUnwindSafe(job)).is_err() {
                    log::error!("a request of the mount panicked; it was answered with an error");
                }
            });
        } else if line.ended {
            return;
        } else {
            line.idle.push(me.clone());
            MutexGuard::unlocked(&mut line, thread::park);
            // `park` may return though nobody called for this thread.
            line.idle.retain(|idle| idle.id() != me.id());
        }
    }
}

impl Drop for Workers {
    fn drop(&mut self) {
        let idle = {
            let mut waiting = self.waiting.lock();
            waiting.ended = true;
            std::mem::take(&mut waiting.idle)
        };
        for thread in idle {
            thread.unpark();
        }
        for thread in self.threads.drain(..) {
            // `work` catches a job's panic, so there is none to report.
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;

    #[test]
    fn as_many_jobs_run_at_once_as_there_are_threads() {
        let workers = Workers::start("test", 3).unwrap();
        // Three jobs that end only once all three have begun.
        let together = Arc::new(Barrier::new(3));
        let (ended, wait) = mpsc::channel();
        for _ in 0..3 {
            let (together, ended) = (Arc::clone(&together), ended.clone());
            workers.run(move || {
                together.wait();
                ended.send(()).unwrap();
            });
        }
        for _ in 0..3 {
            wait.recv_timeout(Duration::from_secs(10)).unwrap();
        }
    }

    #[test]
    fn jobs_that_come_one_at_a_time_are_run_by_one_thread() {
        let workers = Workers::start("test", 4).unwrap();
        let all_idle = || {
            while workers.waiting.lock().idle.len() < 4 {
                thread::yield_now();
            }
        };
        let ran = Arc::new(Mutex::new(Vec::new()));
        for _ in 0..8 {
            all_idle();
            let ran = Arc::clone(&ran);
            workers.run(move || ran.lock().push(thread::current().id()));
        }
        // The end wakes them all, and any could take what is left.
        all_idle();
        let ran = ran.lock();
        assert_eq!(ran.len(), 8);
        assert!(ran.iter().all(|id| *id == ran[0]), "{ran:?}");
    }

    #[test]
    fn a_job_that_panics_ends_only_itself_and_dropping_finishes_the_rest() {
        let workers = Workers::start("test", 1).unwrap();
        let ran = Arc::new(AtomicUsize::new(0));
        let (go, wait) = mpsc::channel::<()>();
        workers.run(move || {
            wait.recv().unwrap();
            panic!("one job");
        });
        for _ in 0..5 {
            let ran = Arc::clone(&ran);
            workers.run(move || {
                ran.fetch_add(1, Ordering::SeqCst);
            });
        }
        assert_eq!(ran.load(Ordering::SeqCst), 0, "all five wait");
        go.send(()).unwrap();
        drop(workers);
        assert_eq!(ran.load(Ordering::SeqCst), 5);
    }
}
