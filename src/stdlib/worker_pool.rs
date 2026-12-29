//! Adds HTTP workers while the ones there are only waiting.
//!
//! A worker runs one request at a time. When every worker waits on a slow
//! service, other requests queue although the processor is idle. With
//! `NTNT_WORKERS_MAX` set, a worker is added when a request is queued and every
//! serving worker keeps waiting. Work that uses the processor adds none,
//! because another worker wouldn't help it.
//!
//! Added workers stay until the server stops. What an app opens during setup,
//! such as a SQLite connection or a KV store, is registered for the process and
//! not for the worker, so one that left would leave those open each time.
//!
//! Calls that wait hold a [`Waiting`] guard. One without a guard counts as
//! work, so forgetting one only means the pool doesn't grow for that call.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How long to leave it after a worker could not start.
const RETRY_DELAY: Duration = Duration::from_secs(30);
/// Added workers that may be lost, by a failed start or a crash, before no more
/// are added. What their setup had opened stays open, so it must not pile up.
const MAX_LOST: usize = 5;
/// Every worker must be found waiting this many times in a row.
const LOOKS: usize = 5;
const LOOK_EVERY: Duration = Duration::from_millis(4);

type Start = Box<dyn Fn(Arc<WorkerPool>, usize) -> std::io::Result<JoinHandle<()>> + Send + Sync>;

pub(crate) struct WorkerPool {
    /// Workers that are always there.
    base: usize,
    max: usize,
    /// Requests in the queue that a visitor still waits for.
    queued: Arc<AtomicUsize>,
    start: Start,
    state: Mutex<State>,
    /// The server may be stuck, or is stopping.
    stuck: Condvar,
    stopped: Condvar,
}

#[derive(Default)]
struct State {
    serving: usize,
    waiting: usize,
    /// Added workers, including one that is starting.
    added: usize,
    starting: bool,
    retry_at: Option<Instant>,
    lost: usize,
    next_id: usize,
    threads: Vec<JoinHandle<()>>,
    closed: bool,
}

impl State {
    fn lose_one(&mut self) {
        self.retry_at = Some(Instant::now() + RETRY_DELAY);
        self.lost += 1;
        if self.lost == MAX_LOST {
            eprintln!(
                "[ERROR] workers: {MAX_LOST} added ones could not start or crashed; none will be added until the server restarts"
            );
        }
    }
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
        start: impl Fn(Arc<WorkerPool>, usize) -> std::io::Result<JoinHandle<()>>
            + Send
            + Sync
            + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            base,
            max,
            queued: Arc::default(),
            start: Box::new(start),
            state: Mutex::new(State {
                next_id: base,
                ..State::default()
            }),
            stuck: Condvar::new(),
            stopped: Condvar::new(),
        })
    }

    /// Nothing panics while it holds the lock halfway through a change, so the
    /// counts are right even after a poisoning. Guards also drop during a
    /// panic, where a second one would end the server.
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Every serving worker is waiting while a request is queued, and another
    /// worker may be added.
    fn is_stuck(&self, state: &State) -> bool {
        !state.closed
            && !state.starting
            && state.serving > 0
            && state.waiting >= state.serving
            && self.base + state.added < self.max
            && state.lost < MAX_LOST
            && self.queued.load(Ordering::Acquire) > 0
    }

    /// Count a request that is about to be queued. The pool hears of it first:
    /// requests whose visitors left can fill the queue, and only a worker
    /// empties it.
    pub(crate) fn enqueue(&self) -> Arc<Queued> {
        self.queued.fetch_add(1, Ordering::AcqRel);
        self.changed();
        Arc::new(Queued {
            queue: self.queued.clone(),
            counted: AtomicBool::new(true),
        })
    }

    /// Call this whenever the server may have become stuck.
    pub(crate) fn changed(&self) {
        if self.is_stuck(&self.state()) {
            self.stuck.notify_one();
        }
    }

    /// Start the thread that adds workers. It looks a few times before it adds
    /// one: a quick query is a wait too, and an added worker stays.
    pub(crate) fn watch(self: &Arc<Self>) -> std::io::Result<()> {
        let pool = self.clone();
        let watcher = std::thread::Builder::new()
            .name("ntnt-workers".into())
            .spawn(move || while pool.next_growth() {})?;
        self.state().threads.push(watcher);
        Ok(())
    }

    /// Wait until the server is stuck and stays so, then add a worker. False
    /// once the server is stopping.
    fn next_growth(self: &Arc<Self>) -> bool {
        let mut state = self.state();
        while !self.is_stuck(&state) {
            if state.closed {
                return false;
            }
            state = self.stuck.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        // After a failed start, a little later even if nothing else happens.
        if let Some(left) = state
            .retry_at
            .and_then(|at| at.checked_duration_since(Instant::now()))
        {
            drop(self.stopped.wait_timeout_while(state, left, |s| !s.closed));
            return true;
        }
        drop(state);
        for _ in 0..LOOKS {
            std::thread::sleep(LOOK_EVERY);
            if !self.is_stuck(&self.state()) {
                return true;
            }
        }
        self.grow();
        true
    }

    /// Add a worker, if the server is still stuck.
    fn grow(self: &Arc<Self>) {
        let mut state = self.state();
        if !self.is_stuck(&state) {
            return;
        }
        let id = state.next_id;
        state.next_id += 1;
        // Threads that have ended need no join at shutdown.
        state.threads.retain(|thread| !thread.is_finished());
        let message = match (self.start)(self.clone(), id) {
            Ok(thread) => {
                state.threads.push(thread);
                state.starting = true;
                state.added += 1;
                format!(
                    "[INFO] workers: adding one ({} of at most {}); the others are waiting and requests are queued",
                    self.base + state.added,
                    self.max
                )
            }
            Err(error) => {
                state.lose_one();
                format!("[WARN] workers: could not add one: {error}")
            }
        };
        drop(state);
        eprintln!("{message}");
    }

    /// Wait for every added worker. Call once the request queue has closed.
    pub(crate) fn join(&self) {
        self.state().closed = true;
        self.stuck.notify_all();
        self.stopped.notify_all();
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

/// A request in the queue. It stops counting when a worker takes it or its
/// visitor leaves, whichever is first.
pub(crate) struct Queued {
    queue: Arc<AtomicUsize>,
    counted: AtomicBool,
}

impl Queued {
    pub(crate) fn taken(&self) {
        if self.counted.swap(false, Ordering::AcqRel) {
            self.queue.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

/// Held on the visitor's side for as long as the visitor waits.
pub(crate) struct Visitor(pub(crate) Arc<Queued>);

impl Drop for Visitor {
    fn drop(&mut self) {
        self.0.taken();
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
        self.0.changed();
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
        self.pool.changed();
        serving
    }
}

impl Drop for Added {
    fn drop(&mut self) {
        let mut state = self.pool.state();
        state.added -= 1;
        if !self.ready {
            state.starting = false;
        }
        // One that ends with the server is not lost.
        if !self.ready || std::thread::panicking() {
            state.lose_one();
        }
        drop(state);
        self.pool.changed();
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
            pool.changed();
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

    /// A pool whose added workers do nothing; the test plays each worker.
    fn pool(base: usize, max: usize) -> (Arc<WorkerPool>, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let started = Arc::new(AtomicUsize::new(0));
        let starts = started.clone();
        let pool = WorkerPool::new(base, max, move |_, _| {
            starts.fetch_add(1, Ordering::SeqCst);
            Ok(std::thread::spawn(|| {}))
        });
        let queued = pool.queued.clone();
        (pool, queued, started)
    }

    #[test]
    fn adds_a_worker_only_when_all_wait_and_a_request_is_queued() {
        let (pool, queued, started) = pool(1, 3);
        let count = || started.load(Ordering::SeqCst);
        let _serving = Serving::start(pool.clone());
        queued.store(1, Ordering::SeqCst);
        // Busy, but not waiting: another worker wouldn't help.
        pool.grow();
        assert_eq!(count(), 0);
        // Waiting, but nothing is queued.
        queued.store(0, Ordering::SeqCst);
        let waiting = Waiting::start();
        pool.grow();
        assert_eq!(count(), 0);
        // A request arrives. One worker is added, and no second while it starts.
        queued.store(1, Ordering::SeqCst);
        pool.grow();
        pool.grow();
        assert_eq!(count(), 1);

        // It serves on its own thread, and waits as well: one more, the last.
        let mut added = Added::new(pool.clone());
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let _serving = added.serve();
                pool.grow();
                assert_eq!(count(), 1, "the new worker is free");
                let _waiting = Waiting::start();
                pool.grow();
                assert_eq!(count(), 2);
            });
        });
        // The last one waits too, but the pool is at its maximum.
        let mut last = Added::new(pool.clone());
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let _serving = last.serve();
                let _waiting = Waiting::start();
                pool.grow();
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
        pool.grow();
        assert_eq!(started.load(Ordering::SeqCst), 1);
        drop(Added::new(pool.clone()));
        assert_eq!(pool.state().added, 0);
        assert!(pool.state().retry_at.unwrap() > Instant::now());
        // The time has come: the watcher tries again without another event.
        pool.state().retry_at = Some(Instant::now());
        assert!(pool.next_growth());
        assert_eq!(started.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn workers_that_keep_failing_are_given_up() {
        let (pool, queued, started) = pool(1, 2);
        queued.store(1, Ordering::SeqCst);
        let _serving = Serving::start(pool.clone());
        let _waiting = Waiting::start();
        for round in 0..MAX_LOST + 2 {
            pool.grow();
            if !pool.state().starting {
                continue;
            }
            // Some fail to start, and some crash in a request.
            let mut added = Added::new(pool.clone());
            let crash = std::thread::spawn(move || {
                let _serving = (round % 2 == 0).then(|| added.serve());
                panic!("expected by this test");
            });
            assert!(crash.join().is_err());
        }
        assert_eq!(started.load(Ordering::SeqCst), MAX_LOST);
    }

    #[test]
    fn a_request_counts_until_it_is_taken_or_its_visitor_leaves() {
        let (pool, queued, _) = pool(1, 2);
        let count = || queued.load(Ordering::SeqCst);
        let (first, second) = (pool.enqueue(), pool.enqueue());
        let visitors = (Visitor(first.clone()), Visitor(second));
        assert_eq!(count(), 2);
        first.taken();
        assert_eq!(count(), 1);
        drop(visitors);
        assert_eq!(count(), 0, "each counts once");
    }

    #[test]
    fn the_watcher_stops_with_the_server() {
        let (pool, _, _) = pool(1, 2);
        pool.watch().unwrap();
        // Returns only once the watcher has ended.
        pool.join();
        assert!(pool.state().threads.is_empty());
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
