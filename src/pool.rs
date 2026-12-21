//! Small fixed worker pool for routine background jobs.
//!
//! Banner fetches, image fetch+decode, discovery probes, codes refreshes,
//! update checks and the Twitch poll used to each spawn their own thread.
//! They now run on one 2-worker pool: the thread count is bounded, and the
//! size matches the app's "at most 2 requests at once" rate-limit rule.
//! Jobs are rare (a few per minute at most), so idle workers simply wait on
//! a condvar — near-zero CPU while nothing runs.
//!
//! Long-running user-initiated jobs (the update download, which can take
//! minutes and reports progress) stay on their own thread so they never
//! block the pool.
//!
//! A job that panics is caught here: the worker survives and the pool keeps
//! serving. Callers that need a readable error reply wrap their job in their
//! own `catch_unwind`; this is the last-resort net.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, OnceLock};

type Job = Box<dyn FnOnce() + Send + 'static>;

/// Workers == the max concurrent-request rule.
const WORKERS: usize = 2;

struct Shared {
    queue: VecDeque<Job>,
}

static POOL: OnceLock<Arc<(Mutex<Shared>, Condvar)>> = OnceLock::new();

fn parts() -> &'static Arc<(Mutex<Shared>, Condvar)> {
    POOL.get_or_init(|| {
        let pool: Arc<(Mutex<Shared>, Condvar)> = Arc::new((
            Mutex::new(Shared {
                queue: VecDeque::new(),
            }),
            Condvar::new(),
        ));
        for _ in 0..WORKERS {
            let pool = Arc::clone(&pool);
            std::thread::spawn(move || loop {
                // Lock recovery instead of unwrap: a poisoned mutex (should
                // not happen — panics are caught below — but cheap to guard)
                // must never stop the pool.
                let job = {
                    let (mutex, cvar) = &*pool;
                    let mut guard = mutex.lock().unwrap_or_else(|e| e.into_inner());
                    loop {
                        if let Some(job) = guard.queue.pop_front() {
                            break job;
                        }
                        guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
                    }
                };
                // Last-resort net: a job that panics is dropped here so the
                // worker (and the pool) survive. Callers that need a readable
                // error reply wrap their own job in catch_unwind.
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
            });
        }
        pool
    })
}

/// Queues `job` on the pool. Never blocks the caller.
pub fn spawn<F>(job: F)
where
    F: FnOnce() + Send + 'static,
{
    let (mutex, cvar) = &**parts();
    let mut guard = mutex.lock().unwrap_or_else(|e| e.into_inner());
    guard.queue.push_back(Box::new(job));
    cvar.notify_one();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn runs_jobs_on_workers() {
        let (tx, rx) = mpsc::channel();
        for i in 0..5 {
            let tx = tx.clone();
            spawn(move || {
                let _ = tx.send(i);
            });
        }
        drop(tx);
        let mut seen = Vec::new();
        for _ in 0..5 {
            seen.push(rx.recv().expect("job must run"));
        }
        seen.sort_unstable();
        assert_eq!(seen, vec![0, 1, 2, 3, 4]);
    }

    #[test]
    fn a_panicking_job_does_not_kill_the_pool() {
        let (_tx, rx): (mpsc::Sender<()>, mpsc::Receiver<()>) = mpsc::channel();
        spawn(|| panic!("job explodes"));
        let (tx2, rx2) = mpsc::channel();
        spawn(move || {
            let _ = tx2.send("still alive");
        });
        assert_eq!(rx2.recv().expect("pool survives a panicking job"), "still alive");
        let _ = rx.recv_timeout(std::time::Duration::from_millis(50));
    }
}