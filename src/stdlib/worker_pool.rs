//! Adds HTTP workers while the ones there are only waiting.
//!
//! A worker runs one request at a time. When every worker waits on a slow
//! service, other requests queue although the processor is idle. With
//! `NTNT_WORKERS_MAX` set, a worker is added when a request is queued and every
//! serving worker is waiting. Work that uses the processor adds none, because
//! another worker wouldn't help it.
//!
//! Added workers stay until the server stops. What an app opens during setup,
//! such as a SQLite connection or a KV store, is registered for the process and
//! not for the worker, so one that left would leave those open each time.
//!
//! Calls that wait hold a [`Waiting`] guard. One without a guard counts as
//! work, so forgetting one only means the pool doesn't grow for that call.

use std::cell::RefCell;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How long to leave it after a worker could not start.
const RETRY_DELAY: Duration = Duration::from_secs(30);

type Start = Box<dyn Fn(Arc<WorkerPool>, usize) -> std::io::Result<JoinHandle<()>> + Send + Sync>;

pub(crate) struct WorkerPool {
    /// Workers that are always there.
    base: usize,
    max: usize,
    /// Requests in the queue.
    queued: Box<dyn Fn() -> usize + Send + Sync>,
    start: Start,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    serving: usize,
    waiting: usize,
    /// Added workers, including one that is starting.
    added: usize,
    starting: bool,
    retry_at: Option<Instant>,
    next_id: usize,
    threads: Vec<JoinHandle<()>>,
}

thread_local! {
    static CURRENT: RefCell<Option<Current>> = const { RefCell::new(None) };
}

struct Current {
    pool: Arc<WorkerPool>,
    /// Waits can nest: `gather` waits for a task, then for its result.
    depth: usize,
}

impl WorkerPool {
    pub(crate) fn new(
        base: usize,
        max: usize,
        queued: impl Fn() -> usize + Send + Sync + 'static,
        start: impl Fn(Arc<WorkerPool>, usize) -> std::io::Result<JoinHandle<()>>
            + Send
            + Sync
            + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            base,
            max,
            queued: Box::new(queued),
            start: Box::new(start),
            state: Mutex::new(State {
                next_id: base,
                ..State::default()
            }),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Add a worker if a request is queued and nobody is about to take it.
    /// Call this whenever either may have become true.
    pub(crate) fn grow_if_stuck(self: &Arc<Self>) {
        let mut state = self.state();
        if state.starting
            || state.serving == 0
            || state.waiting < state.serving
            || self.base + state.added >= self.max
            || (self.queued)() == 0
            || state.retry_at.is_some_and(|at| Instant::now() < at)
        {
            return;
        }
        let id = state.next_id;
        state.next_id += 1;
        // Threads that have ended need no join at shutdown.
        state.threads.retain(|thread| !thread.is_finished());
        match (self.start)(self.clone(), id) {
            Ok(thread) => {
                state.threads.push(thread);
                state.starting = true;
                state.added += 1;
                eprintln!(
                    "[INFO] workers: adding one ({} of at most {}); the others are waiting and requests are queued",
                    self.base + state.added,
                    self.max
                );
            }
            Err(error) => {
                state.retry_at = Some(Instant::now() + RETRY_DELAY);
                eprintln!("[WARN] workers: could not add one: {error}");
            }
        }
    }

    /// Wait for every added worker. Call once the request queue has closed.
    pub(crate) fn join(&self) {
        loop {
            let threads = std::mem::take(&mut self.state().threads);
            if threads.is_empty() {
                return;
            }
            for thread in threads {
                let _ = thread.join();
            }
        }
    }
}

/// Held by a worker thread while it takes requests.
pub(crate) struct Serving(Arc<WorkerPool>);

impl Serving {
    pub(crate) fn start(pool: Arc<WorkerPool>) -> Self {
        pool.state().serving += 1;
        CURRENT.with(|current| {
            *current.borrow_mut() = Some(Current {
                pool: pool.clone(),
                depth: 0,
            });
        });
        Self(pool)
    }
}

impl Drop for Serving {
    fn drop(&mut self) {
        CURRENT.with(|current| *current.borrow_mut() = None);
        self.0.state().serving -= 1;
        // The ones left may all be waiting.
        self.0.grow_if_stuck();
    }
}

/// Held by an added worker's thread from when it is started until it ends.
pub(crate) struct Added {
    pool: Arc<WorkerPool>,
    ready: bool,
}

impl Added {
    pub(crate) fn new(pool: Arc<WorkerPool>) -> Self {
        Self { pool, ready: false }
    }

    /// Setup is done and the worker takes requests. Another can be added when
    /// this one waits too.
    pub(crate) fn serve(&mut self) -> Serving {
        let serving = Serving::start(self.pool.clone());
        let mut state = self.pool.state();
        self.ready = true;
        state.starting = false;
        drop(state);
        serving
    }
}

impl Drop for Added {
    fn drop(&mut self) {
        let mut state = self.pool.state();
        state.added -= 1;
        if !self.ready {
            state.starting = false;
            state.retry_at = Some(Instant::now() + RETRY_DELAY);
        }
        drop(state);
        self.pool.grow_if_stuck();
    }
}

/// Held around a call that waits for something outside this worker. It does
/// nothing on any other thread, or when the pool has a fixed size.
#[must_use]
pub(crate) struct Waiting(());

impl Waiting {
    pub(crate) fn start() -> Self {
        let pool = CURRENT.with(|current| {
            let mut current = current.borrow_mut();
            let current = current.as_mut()?;
            current.depth += 1;
            (current.depth == 1).then(|| current.pool.clone())
        });
        if let Some(pool) = pool {
            pool.state().waiting += 1;
            pool.grow_if_stuck();
        }
        Self(())
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        let pool = CURRENT.with(|current| {
            let mut current = current.borrow_mut();
            let current = current.as_mut()?;
            current.depth -= 1;
            (current.depth == 0).then(|| current.pool.clone())
        });
        if let Some(pool) = pool {
            pool.state().waiting -= 1;
        }
    }
}

/// `NTNT_WORKERS_MAX`, when it allows more workers than there are.
pub(crate) fn configured_max(workers: usize) -> std::result::Result<Option<usize>, String> {
    max_from(std::env::var("NTNT_WORKERS_MAX").ok().as_deref(), workers)
}

fn max_from(value: Option<&str>, workers: usize) -> std::result::Result<Option<usize>, String> {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    match value.parse::<usize>() {
        Ok(max) if max > 0 => Ok((max > workers).then_some(max)),
        _ => Err(format!(
            "NTNT_WORKERS_MAX must be a whole number above 0, not {value:?}"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A pool whose added workers do nothing; the test plays each worker.
    fn pool(base: usize, max: usize) -> (Arc<WorkerPool>, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let (queued, started) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (queue, starts) = (queued.clone(), started.clone());
        let pool = WorkerPool::new(
            base,
            max,
            move || queue.load(Ordering::SeqCst),
            move |_, _| {
                starts.fetch_add(1, Ordering::SeqCst);
                Ok(std::thread::spawn(|| {}))
            },
        );
        (pool, queued, started)
    }

    #[test]
    fn adds_a_worker_only_when_all_wait_and_a_request_is_queued() {
        let (pool, queued, started) = pool(1, 3);
        let count = || started.load(Ordering::SeqCst);
        let _serving = Serving::start(pool.clone());
        queued.store(1, Ordering::SeqCst);
        // Busy, but not waiting: another worker wouldn't help.
        pool.grow_if_stuck();
        assert_eq!(count(), 0);
        // Waiting, but nothing is queued.
        queued.store(0, Ordering::SeqCst);
        let waiting = Waiting::start();
        assert_eq!(count(), 0);
        // A request arrives. One worker is added, and no second while it starts.
        queued.store(1, Ordering::SeqCst);
        pool.grow_if_stuck();
        pool.grow_if_stuck();
        assert_eq!(count(), 1);

        // It serves on its own thread, and waits as well: one more, the last.
        let mut added = Added::new(pool.clone());
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let _serving = added.serve();
                pool.grow_if_stuck();
                assert_eq!(count(), 1, "the new worker is free");
                let _waiting = Waiting::start();
                assert_eq!(count(), 2);
            });
        });
        // The last one waits too, but the pool is at its maximum.
        let mut last = Added::new(pool.clone());
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let _serving = last.serve();
                let _waiting = Waiting::start();
                assert_eq!(count(), 2, "never above the maximum");
            });
        });
        drop(waiting);
    }

    #[test]
    fn nested_waits_count_once() {
        let (pool, _, _) = pool(1, 2);
        let _serving = Serving::start(pool.clone());
        let outer = Waiting::start();
        let inner = Waiting::start();
        assert_eq!(pool.state().waiting, 1);
        drop(inner);
        assert_eq!(pool.state().waiting, 1);
        drop(outer);
        assert_eq!(pool.state().waiting, 0);
        // A task's thread is not a worker.
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let _waiting = Waiting::start();
                assert_eq!(pool.state().waiting, 0);
            });
        });
    }

    #[test]
    fn a_worker_that_cannot_start_is_not_tried_again_at_once() {
        let (pool, queued, started) = pool(1, 2);
        queued.store(1, Ordering::SeqCst);
        let _serving = Serving::start(pool.clone());
        let _waiting = Waiting::start();
        assert_eq!(started.load(Ordering::SeqCst), 1);
        drop(Added::new(pool.clone()));
        assert_eq!(pool.state().added, 0);
        pool.grow_if_stuck();
        assert_eq!(started.load(Ordering::SeqCst), 1);
        pool.state().retry_at = Some(Instant::now());
        pool.grow_if_stuck();
        assert_eq!(started.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn reads_the_maximum() {
        assert_eq!(max_from(None, 2), Ok(None));
        assert_eq!(max_from(Some(" "), 2), Ok(None));
        assert_eq!(max_from(Some("2"), 2), Ok(None));
        assert_eq!(max_from(Some(" 4 "), 2), Ok(Some(4)));
        for wrong in ["0", "-1", "many"] {
            assert!(max_from(Some(wrong), 2).unwrap_err().contains(wrong));
        }
    }
}
