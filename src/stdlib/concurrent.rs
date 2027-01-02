//! std/concurrent module — Structured concurrency primitives
//!
//! Provides channels, tasks (spawn/await), scheduled execution, and cooperative cancellation.
//!
//! ## Architecture
//!
//! A single `ConcurrencyRuntime` (via `LazyLock<ConcurrencyRuntime>`) owns all state:
//! - Tasks, channels, and schedules share one monotonic ID counter (`AtomicU64`).
//! - Task transitions use registry → task-inner lock order; notification is separate.
//!   Channel/schedule operations clone ownership before blocking.
//! - All atomics use `Release`/`Acquire` pairing. No SeqCst, no Relaxed.
//!
//! ## Channels
//!
//! - `close()` removes from map (no `closed` flag). Dropping the `Sender` causes
//!   `recv()` to return `Unit` (disconnected).
//! - `send()` on a removed channel returns `false`.
//! - `recv()` is single-consumer — the receiver `MutexGuard` is held for the blocking duration.
//!   Uses 100ms timeout slices internally for cancellation awareness.
//!
//! ## Tasks
//!
//! - `await_task()` marks state as `Consumed` (the "I'm done with this handle" call).
//! - `try_await()` peeks without consuming and refreshes result inactivity. Recent
//!   tombstones report `consumed`/`expired`; ancient evicted handles return an error.
//! - `cancel_task()` calls `.cancel()` on the task's `CancelToken` (cooperative cancellation via yield points).
//! - All `eval_block` calls are wrapped in `catch_unwind(AssertUnwindSafe(...))`.
//! - Unconsumed public results expire after one hour of inactivity, or under the
//!   100,000-result / 128 MiB estimated serialized-storage budgets, oldest first.
//! - Consumption/expiration drops result/error payloads and registry synchronization
//!   ownership. Compact metadata lasts at most 24 hours / 100,000 records / 64 MiB.
//!   `NTNT_TASK_REMOVAL_TTL` remains an advanced override of compact-history TTL.
//! - Running work is never evicted. Internal parallel/race results belong to their
//!   enclosing operation, not public retention budgets; its guard cancels and
//!   forgets every uncollected child on every exit, without joining slow losers.
//! - Bounds cover estimated retained serialized state and metadata, not execution
//!   captures, allocator scratch, caller-owned results or separately owned channels.
//!
//! ## Schedules
//!
//! - `cancel_schedule()` sets flag AND removes from registry.
//! - Schedule sleep uses `CancelToken::wait_timeout()` for instant wakeup on cancellation.
//! - Zero-duration intervals are rejected.
//! - Tick execution spawns a thread with `catch_unwind` and overlap prevention via `AtomicBool`.
//!
//! ## Cancellation
//!
//! Thread-local `CURRENT_CANCEL_TOKEN` for cooperative cancellation.
//! Yield points: `recv()`, `recv_timeout()`, `sleep_ms()`, `fetch()`.
//! Note: `sleep()` from std/time is NOT cancellation-aware.

use crate::error::IntentError;
use crate::interpreter::{RuntimeCapability, Value};
use crossbeam_channel::{self as crossbeam};
use std::collections::{HashMap, HashSet};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, OnceLock, Weak};
use std::thread;
use std::time::{Duration, Instant};

type Result<T> = std::result::Result<T, IntentError>;

#[cfg(test)]
mod lifecycle_tests;
mod retention;
#[cfg(test)]
mod retention_tests;
#[cfg(test)]
mod stats_tests;
#[cfg(test)]
mod structured_tests;
#[cfg(test)]
mod timer_tests;
pub(crate) use retention::TaskStartGuard;
use retention::*;

// =============================================================================
// CancelToken — cooperative cancellation with instant Condvar wakeup
// =============================================================================

/// Cooperative cancellation token. `cancel()` sets the flag and wakes all
/// threads blocked in `wait_timeout()` instantly. Children additionally observe
/// an immutable parent and a renewable monotonic deadline; they never cancel
/// their parent or own a background thread.
pub struct CancelToken {
    inner: Mutex<CancelState>,
    condvar: Condvar,
    changed: tokio::sync::Notify,
    parent: Option<Arc<CancelToken>>,
}

struct CancelState {
    cancelled: bool,
    deadline: Option<Instant>,
    #[cfg(test)]
    test_now: Option<Instant>,
}

impl CancelState {
    fn now(&self) -> Instant {
        #[cfg(test)]
        {
            // A paused reactor must advance lease observation and its timer together.
            self.test_now
                .unwrap_or_else(|| tokio::time::Instant::now().into_std())
        }
        #[cfg(not(test))]
        Instant::now()
    }

    /// Latch expiry so no subsequent renewal can revive this token.
    fn observe_cancellation(&mut self, parent_cancelled: bool) -> bool {
        self.cancelled |=
            parent_cancelled || self.deadline.is_some_and(|deadline| self.now() >= deadline);
        self.cancelled
    }
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelToken {
    pub fn new() -> Self {
        CancelToken {
            inner: Mutex::new(CancelState {
                cancelled: false,
                deadline: None,
                #[cfg(test)]
                test_now: None,
            }),
            condvar: Condvar::new(),
            changed: tokio::sync::Notify::new(),
            parent: None,
        }
    }

    /// Create a child which cancels on parent cancellation or deadline expiry.
    /// The parent link is immutable and one-way, including when it is absent.
    pub(crate) fn with_parent_deadline(
        parent: Option<Arc<CancelToken>>,
        deadline: Instant,
    ) -> Self {
        CancelToken {
            inner: Mutex::new(CancelState {
                cancelled: false,
                deadline: Some(deadline),
                #[cfg(test)]
                test_now: None,
            }),
            condvar: Condvar::new(),
            changed: tokio::sync::Notify::new(),
            parent,
        }
    }

    #[cfg(test)]
    pub(crate) fn set_test_now(&self, now: Instant) {
        self.inner.lock().unwrap().test_now = Some(now);
        self.wake_waiters();
    }

    /// Replace a live child's deadline and wake waiters to recalculate it.
    /// Returns false for roots, poisoned/cancelled/expired tokens, or a proposed
    /// deadline that is not in the future. Rejection never revives a token.
    pub(crate) fn renew_deadline(&self, deadline: Instant) -> bool {
        let parent_cancelled = self.parent_is_cancelled();
        let mut state = match self.inner.lock() {
            Ok(state) => state,
            Err(_) => return false,
        };
        if state.observe_cancellation(parent_cancelled)
            || state.deadline.is_none()
            || deadline <= state.now()
        {
            return false;
        }
        state.deadline = Some(deadline);
        drop(state);
        self.wake_waiters();
        true
    }

    fn wake_waiters(&self) {
        self.condvar.notify_all();
        self.changed.notify_waiters();
    }

    /// Async counterpart of wait_timeout with no caller deadline. No polling
    /// thread owns the operation. A renewal only schedules a fresh check.
    pub(crate) async fn cancelled(&self) {
        if let Some(parent) = &self.parent {
            tokio::select! {
                _ = Box::pin(parent.cancelled()) => (),
                _ = self.cancelled_here() => (),
            }
        } else {
            self.cancelled_here().await;
        }
    }

    async fn cancelled_here(&self) {
        loop {
            // Observe notify_waiters' generation before the state check so a
            // signal between releasing the lock and polling cannot be lost.
            let changed = self.changed.notified();
            let deadline = {
                let Ok(mut state) = self.inner.lock() else {
                    return;
                };
                if state.observe_cancellation(false) {
                    return;
                }
                let deadline = state.deadline;
                #[cfg(test)]
                let deadline = deadline.filter(|_| state.test_now.is_none());
                deadline
            };
            match deadline {
                Some(at) => tokio::select! {
                    _ = changed => (),
                    _ = tokio::time::sleep_until(at.into()) => (),
                },
                None => changed.await,
            }
        }
    }

    // Never hold our state lock while entering a parent: no nested token locks.
    fn parent_is_cancelled(&self) -> bool {
        self.parent
            .as_ref()
            .is_some_and(|parent| parent.is_cancelled())
    }

    /// Signal cancellation. Sets flag and wakes all waiting threads instantly.
    pub fn cancel(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.cancelled = true;
        drop(guard);
        self.wake_waiters();
    }

    /// Returns true if cancelled, expired, parent-cancelled or mutex-poisoned.
    pub fn is_cancelled(&self) -> bool {
        let parent_cancelled = self.parent_is_cancelled();
        self.inner.lock().map_or(true, |mut state| {
            state.observe_cancellation(parent_cancelled)
        })
    }

    /// Sleep for up to `duration`, waking instantly if explicitly cancelled.
    /// Children wake at their deadline and poll their parent at most every 50ms.
    /// Returns true if cancelled, false if timeout elapsed.
    pub fn wait_timeout(&self, duration: Duration) -> bool {
        let started = Instant::now();
        #[cfg(test)]
        let mut probe = cancel_token_tests::PROBE.take();
        loop {
            let parent_cancelled = self.parent_is_cancelled();
            let mut guard = match self.inner.lock() {
                Ok(g) => g,
                Err(_) => return true,
            };
            if guard.observe_cancellation(parent_cancelled) {
                return true;
            }
            let Some(deadline) = guard.deadline else {
                let condvar = &self.condvar;
                #[cfg(test)]
                let condvar = cancel_token_tests::RootWait(condvar, probe);
                // Preserve root waiting behavior, including spurious wakeups.
                return condvar
                    .wait_timeout_while(guard, duration, |state| !state.cancelled)
                    .map_or(true, |(g, _)| g.cancelled);
            };
            let elapsed = started.elapsed();
            #[cfg(test)]
            let elapsed = probe
                .as_ref()
                .map_or(elapsed, |p| guard.now().duration_since(p.start));
            let remaining = duration.saturating_sub(elapsed);
            if remaining.is_zero() {
                return false;
            }
            let mut wait = remaining.min(deadline.saturating_duration_since(guard.now()));
            if self.parent.is_some() {
                wait = wait.min(Duration::from_millis(50));
            }
            // A plain timed wait lets renewal notifications recalculate the
            // deadline. Holding the state lock until waiting avoids lost wakes.
            #[cfg(test)]
            if let Some(probe) = &mut probe {
                probe.waiting(guard.now(), wait);
                // Manual ticks replace deadline wakeups, but parent cancellation
                // has no notification path and must still use the real poll.
                if self.parent.is_none() {
                    wait = Duration::MAX;
                }
            }
            match self.condvar.wait_timeout(guard, wait) {
                Ok((guard, _)) => drop(guard),
                Err(_) => return true,
            }
        }
    }
}

#[cfg(test)]
mod cancel_token_tests {
    use super::*;
    use std::sync::mpsc;
    use std::sync::{LockResult, WaitTimeoutResult};

    const HANG_GUARD: Duration = Duration::from_secs(60);

    thread_local! {
        pub(super) static PROBE: std::cell::Cell<Option<Probe>> = const { std::cell::Cell::new(None) };
    }

    #[derive(Debug, PartialEq)]
    enum Event {
        Waiting(Instant, Duration),
        ReceivePending,
        Finished(bool),
    }

    // Observe the budget received by the condvar, not the caller's input.
    pub(super) struct RootWait<'a>(pub(super) &'a Condvar, pub(super) Option<Probe>);

    impl RootWait<'_> {
        pub(super) fn wait_timeout_while<'a>(
            mut self,
            guard: MutexGuard<'a, CancelState>,
            duration: Duration,
            condition: impl FnMut(&mut CancelState) -> bool,
        ) -> LockResult<(MutexGuard<'a, CancelState>, WaitTimeoutResult)> {
            if let Some(probe) = &mut self.1 {
                probe.waiting(guard.now(), duration);
            }
            self.0.wait_timeout_while(guard, duration, condition)
        }
    }

    pub(super) struct Probe {
        pub(super) start: Instant,
        last: Option<(Instant, Duration)>,
        events: mpsc::Sender<Event>,
    }

    impl Probe {
        // Report under the token lock: a cancelling or renewing thread cannot
        // get past this point until the waiter releases it in the condvar.
        pub(super) fn waiting(&mut self, now: Instant, wait: Duration) {
            if self.last.replace((now, wait)) != Some((now, wait)) {
                let _ = self.events.send(Event::Waiting(now, wait));
            }
        }
    }

    struct Waiter {
        token: Arc<CancelToken>,
        events: mpsc::Receiver<Event>,
        worker: Option<thread::JoinHandle<()>>,
    }

    impl Waiter {
        fn start(token: &Arc<CancelToken>, start: Instant, duration: Duration) -> Self {
            Self::start_with(token, start, move || sleep_cancellable(duration))
        }

        fn start_with(
            token: &Arc<CancelToken>,
            start: Instant,
            operation: impl FnOnce() -> bool + Send + 'static,
        ) -> Self {
            let (tx, events) = mpsc::channel();
            let child = token.clone();
            let worker = thread::spawn(move || {
                CURRENT_CANCEL_TOKEN.with(|cell| *cell.borrow_mut() = Some(child));
                PROBE.set(Some(Probe {
                    start,
                    last: None,
                    events: tx.clone(),
                }));
                let _ = tx.send(Event::Finished(operation()));
            });
            Self {
                token: token.clone(),
                events,
                worker: Some(worker),
            }
        }

        fn expect(&self, event: Event) {
            assert_eq!(self.events.recv_timeout(HANG_GUARD).unwrap(), event);
        }

        fn finish(mut self, cancelled: bool) {
            self.expect(Event::Finished(cancelled));
            self.worker.take().unwrap().join().unwrap();
        }
    }

    impl Drop for Waiter {
        fn drop(&mut self) {
            if self.worker.is_some() {
                self.token.cancel();
            }
        }
    }

    #[test]
    fn caller_budget_survives_a_wake() {
        let start = Instant::now();
        let budget = Duration::from_secs(2);
        let token = child(None, start, budget * 2);
        let waiter = Waiter::start(&token, start, budget);
        waiter.expect(Event::Waiting(start, budget));
        token.set_test_now(start + budget / 2);
        waiter.expect(Event::Waiting(start + budget / 2, budget / 2));
        token.set_test_now(start + budget);
        waiter.finish(false);
        assert!(!token.is_cancelled());
    }

    #[test]
    fn root_timeout_and_cancellation_are_unchanged() {
        let token = Arc::new(CancelToken::new());
        assert!(!token.is_cancelled());
        assert!(!token.wait_timeout(Duration::ZERO));
        let now = Instant::now();
        token.set_test_now(now);
        let budget = Duration::from_millis(20);
        let waiter = Waiter::start(&token, now, budget);
        waiter.expect(Event::Waiting(now, budget));
        waiter.finish(false);
        assert!(!token.renew_deadline(now + HANG_GUARD));
        assert!(!token.is_cancelled());
        token.cancel();
        token.cancel();
        assert!(token.is_cancelled());
        assert!(token.wait_timeout(Duration::ZERO));
    }

    #[test]
    fn root_cancel_wakes_waiters() {
        let token = Arc::new(CancelToken::new());
        let start = Instant::now();
        token.set_test_now(start);
        // Only cancellation can finish the waits. The separate event receiver
        // bounds a missing wake without letting the worker time out first.
        let first = Waiter::start(&token, start, Duration::MAX);
        first.expect(Event::Waiting(start, Duration::MAX));
        let second = Waiter::start(&token, start, Duration::MAX);
        second.expect(Event::Waiting(start, Duration::MAX));
        token.cancel();
        first.finish(true);
        second.finish(true);
    }

    // Only a completed, empty receive slice proves that recv got past the
    // entry check. The sender stays live and silent until the waiter exits.
    pub(super) fn receive_pending() {
        if let Some(probe) = PROBE.take() {
            let _ = probe.events.send(Event::ReceivePending);
        }
    }

    fn was_cancelled(result: Result<Value>) -> bool {
        matches!(result, Err(IntentError::RuntimeError { message, .. }) if message == "Task cancelled")
    }

    #[test]
    fn sleep_ms_observes_cancellation_after_waiting() {
        let runtime = ConcurrencyRuntime::new();
        let token = Arc::new(CancelToken::new());
        let id = runtime
            .register_task_kind(token.clone(), TaskKind::Spawn)
            .unwrap();
        let now = Instant::now();
        token.set_test_now(now);
        // The probe reports the actual budget under the token lock. Only a
        // cancellation should wake this sleep; HANG_GUARD bounds a lost wake.
        let waiter =
            Waiter::start_with(&token, now, || was_cancelled(concurrent_sleep_ms(i64::MAX)));
        waiter.expect(Event::Waiting(now, Duration::from_millis(i64::MAX as u64)));
        assert!(matches!(
            runtime.cancel_task(id).unwrap(),
            Value::Bool(true)
        ));
        waiter.finish(true);
    }

    #[test]
    fn recv_observes_cancellation_after_waiting() {
        let runtime = Arc::new(ConcurrencyRuntime::new());
        let (sender, receiver) = runtime.create_channel().unwrap();
        let channel = get_handle_id(&receiver, "RxChannel").unwrap();
        let token = Arc::new(CancelToken::new());
        let id = runtime
            .register_task_kind(token.clone(), TaskKind::Spawn)
            .unwrap();
        let worker = runtime.clone();
        let waiter = Waiter::start_with(&token, Instant::now(), move || {
            was_cancelled(worker.recv(channel))
        });
        waiter.expect(Event::ReceivePending);
        assert!(matches!(
            runtime.cancel_task(id).unwrap(),
            Value::Bool(true)
        ));
        waiter.finish(true);
        drop(sender);
    }

    #[test]
    fn poisoned_root_remains_cancelled() {
        let token = Arc::new(CancelToken::new());
        let poisoner = token.clone();
        assert!(thread::spawn(move || {
            let _guard = poisoner.inner.lock().unwrap();
            panic!("poison token state");
        })
        .join()
        .is_err());
        assert!(token.is_cancelled());
        assert!(token.wait_timeout(Duration::ZERO));
        assert!(!token.renew_deadline(Instant::now() + HANG_GUARD));
        token.cancel();
        assert!(token.is_cancelled());
    }

    fn child(
        parent: Option<Arc<CancelToken>>,
        start: Instant,
        lifetime: Duration,
    ) -> Arc<CancelToken> {
        let token = Arc::new(CancelToken::with_parent_deadline(parent, start + lifetime));
        token.set_test_now(start);
        token
    }

    #[test]
    fn unobserved_expiry_rejects_late_renewal() {
        let start = Instant::now();
        let lifetime = Duration::from_secs(1);
        let token = child(None, start, lifetime);
        token.set_test_now(start + lifetime);
        // No is_cancelled() call before renewal: renewal must latch expiry itself.
        assert!(!token.renew_deadline(start + lifetime * 2));
        assert!(token.is_cancelled());
        assert!(token.wait_timeout(Duration::ZERO));
        assert!(!token.renew_deadline(start + lifetime * 3));
    }

    #[test]
    fn already_expired_child_is_cancelled() {
        let start = Instant::now();
        let token = child(None, start, Duration::ZERO);
        assert!(token.is_cancelled());
        assert!(token.wait_timeout(Duration::ZERO));
        assert!(!token.renew_deadline(start + Duration::from_secs(1)));
    }

    #[test]
    fn parent_cancel_wakes_child_wait() {
        let start = Instant::now();
        let parent = Arc::new(CancelToken::new());
        let token = child(Some(parent.clone()), start, Duration::from_secs(5));
        let waiter = Waiter::start(&token, start, Duration::from_secs(2));
        let poll = Duration::from_millis(50);
        waiter.expect(Event::Waiting(start, poll));
        // No child notification or clock advance: only the parent changed.
        parent.cancel();
        waiter.finish(true);
        assert!(token.is_cancelled());
        assert!(!token.renew_deadline(start + Duration::from_secs(5)));
    }

    #[test]
    fn child_cancel_preserves_parent_and_sibling() {
        let start = Instant::now();
        let parent = Arc::new(CancelToken::new());
        let lifetime = Duration::from_secs(5);
        let token = child(Some(parent.clone()), start, lifetime);
        let sibling = child(Some(parent.clone()), start, lifetime);
        let waiter = Waiter::start(&token, start, Duration::from_secs(2));
        waiter.expect(Event::Waiting(start, Duration::from_millis(50)));
        token.cancel();
        waiter.finish(true);
        assert!(!token.renew_deadline(start + lifetime));
        assert!(token.is_cancelled());
        assert!(!parent.is_cancelled());
        assert!(!sibling.is_cancelled());
    }

    #[test]
    fn parent_expiry_propagates_through_child_chain() {
        let start = Instant::now();
        let parent = child(None, start, Duration::from_secs(1));
        let middle = child(Some(parent.clone()), start, Duration::from_secs(5));
        let grandchild = child(Some(middle), start, Duration::from_secs(5));
        assert!(!grandchild.is_cancelled());
        parent.set_test_now(start + Duration::from_secs(1));
        assert!(!grandchild.renew_deadline(start + Duration::from_secs(10)));
        assert!(grandchild.is_cancelled());
        assert!(grandchild.wait_timeout(Duration::ZERO));
    }

    #[test]
    fn shortened_deadline_wakes_waiters_to_recalculate() {
        let start = Instant::now();
        let budget = Duration::from_secs(2);
        let shorter = Duration::from_millis(40);
        let token = child(None, start, Duration::from_secs(5));
        let waiter = Waiter::start(&token, start, budget);
        waiter.expect(Event::Waiting(start, budget));
        assert!(token.renew_deadline(start + shorter));
        // Only renewal can trigger this recalculation; do not tick first.
        waiter.expect(Event::Waiting(start, shorter));
        token.set_test_now(start + shorter);
        waiter.finish(true);
    }

    #[test]
    fn invalid_renewal_leaves_live_deadline_unchanged() {
        let start = Instant::now();
        let lifetime = Duration::from_secs(5);
        let token = child(None, start, lifetime);
        assert!(!token.renew_deadline(start));
        assert!(!token.is_cancelled());
        assert_eq!(token.inner.lock().unwrap().deadline, Some(start + lifetime));
    }

    #[test]
    fn renewal_extends_an_existing_wait() {
        let start = Instant::now();
        let original = Duration::from_millis(200);
        let budget = Duration::from_millis(350);
        let token = child(None, start, original);
        let waiter = Waiter::start(&token, start, budget);
        waiter.expect(Event::Waiting(start, original));
        assert!(token.renew_deadline(start + Duration::from_secs(2)));
        waiter.expect(Event::Waiting(start, budget));
        token.set_test_now(start + original);
        waiter.expect(Event::Waiting(start + original, budget - original));
        token.set_test_now(start + budget);
        waiter.finish(false);
        assert!(!token.is_cancelled());
    }

    #[test]
    fn child_deadline_cancels_sleep() {
        let start = Instant::now();
        let lifetime = Duration::from_millis(40);
        // Cancellation wins even when the caller's own budget expires on the same tick.
        for budget in [lifetime, Duration::from_secs(2)] {
            let token = child(None, start, lifetime);
            let waiter = Waiter::start(&token, start, budget);
            waiter.expect(Event::Waiting(start, lifetime));
            token.set_test_now(start + lifetime);
            waiter.finish(true);
            assert!(token.is_cancelled());
        }
    }
}

// =============================================================================
// Thread-local cancellation token (cooperative cancellation)
// =============================================================================

thread_local! {
    /// Set by the task's thread to point at the task's cancellation token.
    /// Yield-point functions check this to honour cooperative cancellation.
    pub static CURRENT_CANCEL_TOKEN: std::cell::RefCell<Option<Arc<CancelToken>>> =
        const { std::cell::RefCell::new(None) };
}

#[derive(Clone, Default)]
struct TaskContext {
    invariants: HashMap<String, Vec<crate::ast::Expression>>,
    script: Option<String>,
    /// Keeps the caller's request body limit when a task does the parsing.
    body_len: usize,
}

thread_local! {
    static TASK_CONTEXT: std::cell::RefCell<TaskContext> = std::cell::RefCell::default();
}

/// Native functions whose children inherit the caller's task context.
pub(crate) fn starts_tasks(fn_name: &str) -> bool {
    matches!(
        fn_name,
        "spawn" | "after" | "schedule" | "parallel" | "race" | "gather"
    )
}

/// Expose the caller's context only while capturing tasks, including on unwind.
pub(crate) fn with_task_context<T>(
    invariants: &HashMap<String, Vec<crate::ast::Expression>>,
    script: Option<&str>,
    f: impl FnOnce() -> T,
) -> T {
    struct Restore(TaskContext);
    impl Drop for Restore {
        fn drop(&mut self) {
            TASK_CONTEXT.with(|cell| cell.replace(std::mem::take(&mut self.0)));
        }
    }
    let _restore = Restore(TASK_CONTEXT.with(|cell| {
        cell.replace(TaskContext {
            invariants: invariants.clone(),
            script: script.map(str::to_owned),
            body_len: crate::stdlib::body_values::current_body_len(),
        })
    }));
    f()
}

/// Check if the current thread's task has been cancelled.
/// Called at yield points: recv, recv_timeout, sleep_ms, http_fetch, http_get.
pub fn is_current_task_cancelled() -> bool {
    CURRENT_CANCEL_TOKEN.with(|cell| {
        cell.borrow()
            .as_ref()
            .map(|t| t.is_cancelled())
            .unwrap_or(false)
    })
}

/// Sleep for up to `duration`, waking instantly on cancellation.
/// Returns true if cancelled, false if duration elapsed.
pub fn sleep_cancellable(duration: Duration) -> bool {
    CURRENT_CANCEL_TOKEN.with(|cell| match cell.borrow().as_ref() {
        Some(token) => token.wait_timeout(duration),
        None => {
            thread::sleep(duration);
            false
        }
    })
}

/// Return Err if the current task is cancelled, for use at yield points.
fn check_cancellation() -> Result<()> {
    if is_current_task_cancelled() {
        Err(IntentError::runtime_error("Task cancelled".to_string()))
    } else {
        Ok(())
    }
}

// =============================================================================
// SerializedValue — thread-safe value transmission
// =============================================================================

/// Serialized value for thread-safe transmission across task/channel boundaries.
///
/// Each NTNT value type has a dedicated variant — no marker keys that could
/// collide with user data.
#[derive(Debug, Clone)]
pub(crate) enum SerializedValue {
    Unit,
    Int(i64),
    Float(f64),
    Bool(bool),
    String(String),
    Array(Vec<SerializedValue>),
    PackedArray(Arc<Vec<u8>>),
    Map(HashMap<String, SerializedValue>),
    /// Struct with type name and serialized fields.
    Struct {
        name: String,
        fields: HashMap<String, SerializedValue>,
    },
    /// Enum variant with enum name, variant name, and associated values.
    EnumValue {
        enum_name: String,
        variant: String,
        values: Vec<SerializedValue>,
    },
    /// Task handle — just the ID.
    TaskHandle(u64),
    /// Sender handle — carries the Arc<Sender> so it disconnects naturally on drop.
    TxChannelHandle(u64, Arc<crossbeam::Sender<SerializedValue>>),
    /// Receiver handle; the receiver itself lives in the registry.
    RxChannelHandle(Arc<RxOwner>),
    /// Schedule handle — just the ID.
    ScheduleHandle(u64),
    /// Broadcast bus — shared native authority, explicitly capturable by tasks.
    Broadcast(Arc<crate::stdlib::realtime::Bus>),
}

impl SerializedValue {
    /// Convert from Value to SerializedValue.
    /// Only serializable types are accepted; closures and NativeFunctions produce an error.
    pub(crate) fn from_value(value: &Value) -> Result<Self> {
        match value {
            Value::Unit => Ok(SerializedValue::Unit),
            Value::Int(i) => Ok(SerializedValue::Int(*i)),
            Value::Float(f) => Ok(SerializedValue::Float(*f)),
            Value::Bool(b) => Ok(SerializedValue::Bool(*b)),
            Value::String(s) => Ok(SerializedValue::String(s.clone())),
            Value::Array(arr) => {
                if let Some(bytes) = arr.shared_bytes() { return Ok(Self::PackedArray(bytes.clone())); }
                let serialized: Result<Vec<_>> = arr.iter().map(Self::from_value).collect();
                Ok(SerializedValue::Array(serialized?))
            }
            Value::Map(map) => {
                let mut serialized = HashMap::new();
                for (k, v) in map {
                    serialized.insert(k.clone(), Self::from_value(v)?);
                }
                Ok(SerializedValue::Map(serialized))
            }
            Value::Struct { name, fields } => {
                let mut serialized = HashMap::new();
                for (k, v) in fields {
                    serialized.insert(k.clone(), Self::from_value(v)?);
                }
                Ok(SerializedValue::Struct {
                    name: name.clone(),
                    fields: serialized,
                })
            }
            Value::EnumValue {
                enum_name,
                variant,
                values,
            } => {
                let vals: Result<Vec<_>> = values.iter().map(Self::from_value).collect();
                Ok(SerializedValue::EnumValue {
                    enum_name: enum_name.clone(),
                    variant: variant.clone(),
                    values: vals?,
                })
            }
            Value::TaskHandle(id) => Ok(SerializedValue::TaskHandle(*id)),
            Value::ProbeHandle(_) => Err(IntentError::type_error("ProbeHandle cannot transfer between tasks or channels")),
            Value::TcpListener(_) | Value::TcpStream(_) | Value::TcpReader(_) => Err(IntentError::type_error("TCP handles cannot transfer between tasks or channels")),
            Value::TempFile(_) | Value::TempDir(_) => Err(IntentError::type_error("Temporary handles cannot transfer between tasks or channels")),
            Value::ProcessHandle(_) => Err(IntentError::type_error(
                "Process handles cannot cross task or channel boundaries".to_string(),
            )),
            Value::TxChannelHandle(id, cs) => {
                // Downcast the opaque Arc<dyn Any> back to Arc<Sender<SerializedValue>>.
                // This clone keeps the sender alive in the spawned task.
                let sender_arc = Arc::clone(&cs.0)
                    .downcast::<crossbeam::Sender<SerializedValue>>()
                    .map_err(|_| {
                        IntentError::runtime_error(
                            "Internal: TxChannelHandle contains unexpected sender type".to_string(),
                        )
                    })?;
                Ok(SerializedValue::TxChannelHandle(*id, sender_arc))
            }
            Value::RxChannelHandle(rx) => Ok(SerializedValue::RxChannelHandle(Arc::clone(rx))),
            Value::ScheduleHandle(id) => Ok(SerializedValue::ScheduleHandle(*id)),
            Value::Broadcast(bus) => Ok(SerializedValue::Broadcast(Arc::clone(bus))),
            _ => Err(IntentError::type_error(
                "Only serializable types (Int, Float, String, Bool, Array, Map, Struct, Enum) can be sent across task boundaries".to_string(),
            )),
        }
    }

    /// Convert back to Value.
    pub(crate) fn to_value(&self) -> Value {
        match self {
            SerializedValue::Unit => Value::Unit,
            SerializedValue::Int(i) => Value::Int(*i),
            SerializedValue::Float(f) => Value::Float(*f),
            SerializedValue::Bool(b) => Value::Bool(*b),
            SerializedValue::String(s) => Value::String(s.clone()),
            Self::PackedArray(bytes) => {
                Value::Array(crate::interpreter::Array::packed(bytes.clone()))
            }
            SerializedValue::Array(arr) => Value::Array(arr.iter().map(|v| v.to_value()).collect()),
            SerializedValue::Map(map) => {
                let mut result = HashMap::new();
                for (k, v) in map {
                    result.insert(k.clone(), v.to_value());
                }
                Value::Map(result)
            }
            SerializedValue::Struct { name, fields } => {
                let mut result = HashMap::new();
                for (k, v) in fields {
                    result.insert(k.clone(), v.to_value());
                }
                Value::Struct {
                    name: name.clone(),
                    fields: result,
                }
            }
            SerializedValue::EnumValue {
                enum_name,
                variant,
                values,
            } => Value::EnumValue {
                enum_name: enum_name.clone(),
                variant: variant.clone(),
                values: values.iter().map(|v| v.to_value()).collect(),
            },
            SerializedValue::TaskHandle(id) => Value::TaskHandle(*id),
            SerializedValue::TxChannelHandle(id, sender_arc) => Value::TxChannelHandle(
                *id,
                crate::interpreter::ChannelSender(
                    Arc::clone(sender_arc) as Arc<dyn std::any::Any + Send + Sync>
                ),
            ),
            SerializedValue::RxChannelHandle(rx) => Value::RxChannelHandle(Arc::clone(rx)),
            SerializedValue::ScheduleHandle(id) => Value::ScheduleHandle(*id),
            SerializedValue::Broadcast(bus) => Value::Broadcast(Arc::clone(bus)),
        }
    }
}

// =============================================================================
// Task states
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TaskState {
    Running,
    Completed,
    Failed,
    Panicked,
    /// Result was consumed by await_task — handle is spent.
    Consumed,
    /// Result was discarded under the inactivity or storage retention policy.
    Expired,
}

impl TaskState {
    fn is_terminal(self) -> bool {
        matches!(
            self,
            TaskState::Completed
                | TaskState::Failed
                | TaskState::Panicked
                | TaskState::Consumed
                | TaskState::Expired
        )
    }
}

// =============================================================================
// Task entry
// =============================================================================

/// Mutable task state protected by a single mutex. Updated atomically in `finalize_task()`.
pub(crate) struct TaskInner {
    pub(crate) state: TaskState,
    pub(crate) result: Option<SerializedValue>,
    pub(crate) error_msg: Option<String>,
    pub(crate) completed_at: Option<Instant>,
}

struct TaskEntry {
    kind: TaskKind,
    gather: Option<Arc<GatherState>>,
    created_at: Instant,
    started_at: Option<Instant>,
    /// Core mutable state — one lock instead of four.
    inner: Arc<Mutex<TaskInner>>,
    /// Cooperative cancellation token. `cancel_task()` calls `.cancel()` for instant wakeup.
    cancelled: Arc<CancelToken>,
    /// Last time `try_await()` checked this task (prevents reaping active handles).
    last_checked_at: Option<Instant>,
    retained_bytes: usize,
    /// Condvar notified by `finalize_task()` when the task reaches a terminal state.
    /// `await_task()` waits on this instead of polling with `thread::sleep`.
    completed_notify: Arc<(Mutex<bool>, Condvar)>,
}

/// Cloned Arcs for operating on a task outside the registry lock.
/// Replaces the old 6-tuple return from `get_task_arcs()`.
pub(crate) struct TaskArcs {
    pub(crate) inner: Arc<Mutex<TaskInner>>,
    pub(crate) completed_notify: Arc<(Mutex<bool>, Condvar)>,
}

// =============================================================================
// Channel entry — no `closed` flag, close = remove from map
// =============================================================================

type SharedReceiver = Arc<Mutex<crossbeam::Receiver<SerializedValue>>>;

struct ChannelEntry {
    /// The receiver end. The sender lives entirely in TxChannelHandle values — when all
    /// TxChannelHandle clones for this channel are dropped, the Arc<Sender> refcount hits
    /// zero, the Sender drops, and recv() sees Disconnected → returns Unit automatically.
    /// No sentinel injection required.
    receiver: Arc<Mutex<crossbeam::Receiver<SerializedValue>>>,
    /// Weak probe to the sender Arc. When all TxChannelHandle clones are dropped, this
    /// becomes dead (upgrade() returns None). Used by the channel reaper to detect
    /// orphaned channels where close() was never called.
    sender_probe: Weak<dyn std::any::Any + Send + Sync>,
    /// Dead once every copy of the receiver handle is gone, so nobody can read
    /// what is left.
    receiver_probe: Weak<RxOwner>,
}

/// The ID of a channel, shared by every copy of its receiver handle.
#[derive(Debug)]
pub struct RxOwner(pub(crate) u64);

// =============================================================================
// Schedule entry
// =============================================================================

struct ScheduleEntry {
    cancelled: Arc<CancelToken>,
}

// =============================================================================
// ConcurrencyRuntime — single struct owns all state
// =============================================================================

/// The single concurrency runtime. One `static RUNTIME: LazyLock<ConcurrencyRuntime>`.
///
/// **Task lock discipline:** registry → inner, never the reverse. Waiting and
/// notification use a separate mutex with neither registry nor inner held.
/// User callbacks and interpreter execution never run under registry locks.
pub struct ConcurrencyRuntime {
    /// Monotonic ID counter shared by tasks, channels, and schedules.
    id_counter: AtomicU64,
    /// Reserved slots, including forgotten children until they finish.
    pub(crate) active_tasks: AtomicU64,
    #[cfg(test)]
    test_task_limit: Option<u64>,
    /// Running/unconsumed entries plus bounded compact history; coherent accounting.
    tasks: Mutex<TaskRegistry>,
    retention: RetentionPolicy,
    /// Channel registry. close() = remove from this map.
    channels: Mutex<HashMap<u64, ChannelEntry>>,
    /// Schedule registry. cancel_schedule() = set flag + remove.
    schedules: Mutex<HashMap<u64, ScheduleEntry>>,
    /// Last time the inline reaper ran. Used to rate-limit reap_expired_tasks() calls on
    /// spawn()/after() to at most once per 10 seconds, avoiding O(n) Arc clones on every spawn.
    last_inline_reap: Mutex<Instant>,
}

impl ConcurrencyRuntime {
    // Private unit-test registries must not inherit a caller's process limit.
    #[cfg(test)]
    fn new() -> Self {
        Self {
            test_task_limit: Some(DEFAULT_MAX_TASKS),
            ..Self::for_process()
        }
    }

    fn for_process() -> Self {
        ConcurrencyRuntime {
            id_counter: AtomicU64::new(1),
            active_tasks: AtomicU64::new(0),
            #[cfg(test)]
            test_task_limit: None,
            tasks: Mutex::new(TaskRegistry::default()),
            retention: RetentionPolicy::default(),
            channels: Mutex::new(HashMap::new()),
            schedules: Mutex::new(HashMap::new()),
            last_inline_reap: Mutex::new(Instant::now()),
        }
    }

    fn next_id(&self) -> u64 {
        self.id_counter.fetch_add(1, AtomicOrdering::Release)
    }

    // -------------------------------------------------------------------------
    // Reaper — enforce bounded result and compact-history retention
    // -------------------------------------------------------------------------

    /// Rate-limited wrapper around `reap_expired_tasks`. Only runs the full reap if at least
    /// 10 seconds have elapsed since the last inline reap. This avoids O(n) Arc clones on
    /// every `spawn()`/`after()` call when many tasks are in the registry.
    pub(crate) fn try_reap_expired_tasks(&self) {
        let should_reap = {
            let last = match self.last_inline_reap.lock() {
                Ok(l) => *l,
                Err(_) => return,
            };
            last.elapsed() >= Duration::from_secs(10)
        };
        if should_reap {
            self.reap_expired_tasks();
            if let Ok(mut last) = self.last_inline_reap.lock() {
                *last = Instant::now();
            }
        }
    }

    /// Periodic fallback for quiet processes. Transitions are serialized with
    /// await, observation and completion under registry -> inner lock order.
    fn reap_expired_tasks(&self) {
        self.reap_tasks_at(Instant::now());
    }

    fn reap_tasks_at(&self, now: Instant) {
        self.tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .enforce(now, &self.retention);
    }

    // -------------------------------------------------------------------------
    // Channel reaper — remove orphaned channels
    // -------------------------------------------------------------------------

    /// Reap channels where all senders have been dropped and no messages remain.
    /// This prevents memory leaks from channels where `close()` is never called.
    ///
    /// A channel is considered dead when:
    /// 1. `sender_probe.upgrade()` returns None (all TxChannelHandle clones dropped), AND
    /// 2. The crossbeam receiver is empty (no buffered messages to consume), or
    ///    every receiver handle is gone, so nobody can consume them.
    fn reap_disconnected_channels(&self) {
        // Step 1: Lock registry, find candidates where sender_probe is dead
        let candidates: Vec<(u64, bool, SharedReceiver)> = {
            let channels = match self.channels.lock() {
                Ok(c) => c,
                Err(_) => return,
            };
            channels
                .iter()
                .filter(|(_, entry)| entry.sender_probe.upgrade().is_none())
                .map(|(id, entry)| {
                    let unreadable = entry.receiver_probe.strong_count() == 0;
                    (*id, unreadable, Arc::clone(&entry.receiver))
                })
                .collect()
        };
        // Registry lock dropped here

        if candidates.is_empty() {
            return;
        }

        // Step 2: Check if channels are fully drained (sender dead + no messages remaining)
        let mut ids_to_remove = Vec::new();
        for (id, unreadable, receiver) in &candidates {
            if let Ok(rx) = receiver.lock() {
                if *unreadable || rx.is_empty() {
                    ids_to_remove.push(*id);
                }
            }
        }

        // Step 3: Remove dead channels from registry
        if !ids_to_remove.is_empty() {
            if let Ok(mut channels) = self.channels.lock() {
                for id in &ids_to_remove {
                    channels.remove(id);
                }
            }
        }
    }

    // -------------------------------------------------------------------------
    // Channels
    // -------------------------------------------------------------------------

    /// Create a new channel. Returns (tx_value, rx_value) — the sender and receiver handles.
    /// The sender Arc lives entirely in TxChannelHandle; the registry holds only the receiver.
    fn create_channel(&self) -> Result<(Value, Value)> {
        let id = self.next_id();
        let (tx, rx) = crossbeam::unbounded::<SerializedValue>();
        // Create the type-erased sender Arc and a Weak probe before moving into the entry.
        // The Weak lets the channel reaper detect when all TxChannelHandle clones have dropped.
        let sender_arc: Arc<dyn std::any::Any + Send + Sync> = Arc::new(tx);
        let sender_probe = Arc::downgrade(&sender_arc);
        let rx_owner = Arc::new(RxOwner(id));
        let entry = ChannelEntry {
            receiver: Arc::new(Mutex::new(rx)),
            sender_probe,
            receiver_probe: Arc::downgrade(&rx_owner),
        };
        let mut channels = self
            .channels
            .lock()
            .map_err(|_| IntentError::runtime_error("Channel registry poisoned".to_string()))?;
        channels.insert(id, entry);
        drop(channels);
        let tx_val = Value::TxChannelHandle(id, crate::interpreter::ChannelSender(sender_arc));
        let rx_val = Value::RxChannelHandle(rx_owner);
        Ok((tx_val, rx_val))
    }

    /// Clone the receiver Arc from the channel registry.
    /// Returns None if channel_id is not in the registry (closed/removed).
    fn get_receiver_arc(
        &self,
        channel_id: u64,
    ) -> Result<Option<Arc<Mutex<crossbeam::Receiver<SerializedValue>>>>> {
        let channels = self
            .channels
            .lock()
            .map_err(|_| IntentError::runtime_error("Channel registry poisoned".to_string()))?;
        Ok(channels.get(&channel_id).map(|e| Arc::clone(&e.receiver)))
    }

    /// Lock a receiver Arc, returning the guard.
    fn lock_receiver(
        receiver: &Arc<Mutex<crossbeam::Receiver<SerializedValue>>>,
    ) -> Result<MutexGuard<'_, crossbeam::Receiver<SerializedValue>>> {
        receiver
            .lock()
            .map_err(|_| IntentError::runtime_error("Channel receiver poisoned".to_string()))
    }

    fn recv(&self, channel_id: u64) -> Result<Value> {
        check_cancellation()?;
        let Some(receiver) = self.get_receiver_arc(channel_id)? else {
            return Ok(Value::Unit);
        };
        let rx = Self::lock_receiver(&receiver)?;
        // Use 100ms timeout slices so recv() is a true cancellation yield point.
        // Without this, a cancelled task blocked on recv() would hang forever
        // if the sender never sends or drops.
        loop {
            check_cancellation()?;
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(serialized) => return Ok(serialized.to_value()),
                Err(crossbeam::RecvTimeoutError::Timeout) => {
                    #[cfg(test)]
                    cancel_token_tests::receive_pending();
                }
                Err(crossbeam::RecvTimeoutError::Disconnected) => return Ok(Value::Unit),
            }
        }
    }

    fn recv_timeout(&self, channel_id: u64, timeout_ms: i64) -> Result<Value> {
        check_cancellation()?;
        let total_ms = if timeout_ms < 0 { 0 } else { timeout_ms as u64 };
        let Some(receiver) = self.get_receiver_arc(channel_id)? else {
            return Ok(Value::none());
        };
        let rx = Self::lock_receiver(&receiver)?;
        let deadline = Instant::now() + Duration::from_millis(total_ms);
        loop {
            check_cancellation()?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(Value::none());
            }
            let slice = remaining.min(Duration::from_millis(100));
            match rx.recv_timeout(slice) {
                Ok(serialized) => return Ok(Value::some(serialized.to_value())),
                Err(crossbeam::RecvTimeoutError::Timeout) => continue,
                Err(crossbeam::RecvTimeoutError::Disconnected) => return Ok(Value::none()),
            }
        }
    }

    fn try_recv(&self, channel_id: u64) -> Result<Value> {
        let Some(receiver) = self.get_receiver_arc(channel_id)? else {
            return Ok(Value::none());
        };
        let rx = Self::lock_receiver(&receiver)?;
        match rx.try_recv() {
            Ok(serialized) => Ok(Value::some(serialized.to_value())),
            Err(crossbeam::TryRecvError::Empty) => Ok(Value::none()),
            Err(crossbeam::TryRecvError::Disconnected) => Ok(Value::none()),
        }
    }

    fn close_channel(&self, channel_id: u64) -> bool {
        // close() = remove receiver from map. recv(rx) on a removed channel_id immediately
        // returns Unit (id not found in registry).
        //
        // Note: if an in-flight recv/recv_timeout/select already cloned the receiver Arc,
        // the crossbeam Receiver stays alive until those clones drop. send(tx) may still
        // succeed for those in-flight operations. Once all clones are dropped, the Receiver
        // drops and send() returns false (Disconnected). This is eventual, not immediate.
        let mut channels = match self.channels.lock() {
            Ok(c) => c,
            Err(_) => return false,
        };
        channels.remove(&channel_id).is_some()
    }

    /// Get a cloned crossbeam Receiver for use in select().
    /// crossbeam Receivers are Clone, so this doesn't need the Mutex.
    fn get_receiver_clone(&self, channel_id: u64) -> Option<crossbeam::Receiver<SerializedValue>> {
        let channels = self.channels.lock().ok()?;
        let entry = channels.get(&channel_id)?;
        // Lock the receiver Mutex just to clone the underlying crossbeam Receiver
        let rx = entry.receiver.lock().ok()?;
        Some(rx.clone())
    }

    // -------------------------------------------------------------------------
    // Tasks
    // -------------------------------------------------------------------------

    // Before capturing a closure this is only a fast rejection. Registration
    // checks again with the registry locked, after competing captures may finish.
    fn check_task_limit(&self) -> Result<()> {
        #[cfg(test)]
        let limit = self.test_task_limit.unwrap_or_else(max_tasks);
        #[cfg(not(test))]
        let limit = max_tasks();
        if self.active_tasks.load(AtomicOrdering::Acquire) >= limit {
            return Err(IntentError::runtime_error(format!(
                "Maximum concurrent task limit reached ({limit}). Set NTNT_MAX_TASKS to increase the limit."
            )));
        }
        Ok(())
    }

    /// Register a job worker. TaskStartGuard rolls back a failed thread start.
    pub(crate) fn register_task(&self, cancelled: Arc<CancelToken>) -> Result<u64> {
        self.register_task_kind(cancelled, TaskKind::Worker)
    }

    fn register_task_kind(&self, cancelled: Arc<CancelToken>, kind: TaskKind) -> Result<u64> {
        self.register_child(cancelled, kind, None)
    }

    fn register_child(
        &self,
        cancelled: Arc<CancelToken>,
        kind: TaskKind,
        gather: Option<Arc<GatherState>>,
    ) -> Result<u64> {
        let entry = TaskEntry {
            kind,
            gather,
            created_at: Instant::now(),
            started_at: None,
            inner: Arc::new(Mutex::new(TaskInner {
                state: TaskState::Running,
                result: None,
                error_msg: None,
                completed_at: None,
            })),
            cancelled,
            last_checked_at: None,
            retained_bytes: 0,
            completed_notify: Arc::new((Mutex::new(false), Condvar::new())),
        };
        let mut tasks = self
            .tasks
            .lock()
            .map_err(|_| IntentError::runtime_error("Task registry poisoned".to_string()))?;
        // A sibling may have failed while the caller was copying the closure.
        // Publication and admission use the same registry lock.
        if let Some(group) = &entry.gather {
            group.check_open()?;
        }
        // Every task kind takes its slot here, before releasing the lock.
        self.check_task_limit()?;
        let id = self.next_id();
        tasks.entries.insert(id, entry);
        self.active_tasks.fetch_add(1, AtomicOrdering::Release);
        Ok(id)
    }

    pub(crate) fn mark_task_started(&self, task_id: u64) {
        let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = tasks.entries.get_mut(&task_id) {
            entry.started_at = Some(Instant::now());
        }
    }

    pub(crate) fn task_is_running(&self, task_id: u64) -> bool {
        let tasks = self.tasks.lock().unwrap_or_else(|error| error.into_inner());
        let Some(entry) = tasks.entries.get(&task_id) else {
            return false;
        };
        let is_running = entry
            .inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .state
            == TaskState::Running;
        is_running
    }

    /// Get cloned Arcs for a task's core state.
    /// Returns Ok(None) if the task doesn't exist, Err if the registry mutex is poisoned.
    pub(crate) fn get_task_arcs(&self, task_id: u64) -> Result<Option<TaskArcs>> {
        let tasks = self
            .tasks
            .lock()
            .map_err(|_| IntentError::runtime_error("Task registry poisoned".to_string()))?;
        Ok(tasks.entries.get(&task_id).map(|entry| TaskArcs {
            inner: Arc::clone(&entry.inner),
            completed_notify: Arc::clone(&entry.completed_notify),
        }))
    }

    /// `await_task(handle)` — blocks until task completes, then marks as Consumed.
    /// Returns `Result`: `Ok(value)` or `Err(message)`.
    fn await_task(&self, task_id: u64) -> Result<Value> {
        self.reap_tasks_at(Instant::now());
        let arcs = match self.get_task_arcs(task_id)? {
            Some(arcs) => arcs,
            None => {
                let tasks = self
                    .tasks
                    .lock()
                    .map_err(|_| IntentError::runtime_error("Task registry poisoned"))?;
                let message = match tasks.history.get(&task_id).map(|record| record.state) {
                    Some(TaskState::Consumed) => "Task result already consumed by await_task",
                    Some(TaskState::Expired) => {
                        "Task handle expired (result retention limit reached)"
                    }
                    _ => "Invalid or unknown task handle",
                };
                return Err(IntentError::runtime_error(message));
            }
        };

        // Check for already-consumed or expired handles
        {
            let inner = arcs
                .inner
                .lock()
                .map_err(|_| IntentError::runtime_error("Task inner mutex poisoned".to_string()))?;
            match inner.state {
                TaskState::Consumed => {
                    return Err(IntentError::runtime_error(
                        "Task result already consumed by await_task".to_string(),
                    ))
                }
                TaskState::Expired => {
                    return Err(IntentError::runtime_error(
                        "Task handle expired (result retention limit reached)".to_string(),
                    ))
                }
                _ => {}
            }
        }

        // Wait for terminal state using Condvar (50ms timeout for cancellation checks).
        //
        // Lock ordering safety: `inner` and `completed_notify` are never held simultaneously.
        // Each loop iteration: check inner (acquire+release), then wait on condvar
        // (acquire+release). This matches finalize_task(), which also acquires them
        // sequentially (inner first, then completed_notify), preventing ABBA deadlocks.
        let (lock, cvar) = &*arcs.completed_notify;
        loop {
            check_cancellation()?;
            {
                let inner = arcs.inner.lock().map_err(|_| {
                    IntentError::runtime_error("Task inner mutex poisoned".to_string())
                })?;
                if inner.state.is_terminal() {
                    break;
                }
            }
            // inner lock is dropped before acquiring notify lock — no nesting
            let guard = lock.lock().map_err(|_| {
                IntentError::runtime_error("Task notify mutex poisoned".to_string())
            })?;
            let (_guard, _) = cvar
                .wait_timeout(guard, Duration::from_millis(50))
                .map_err(|_| {
                    IntentError::runtime_error("Task notify mutex poisoned during wait".to_string())
                })?;
            // notify lock dropped at end of scope before next iteration checks inner
        }

        // All task transitions use registry -> inner lock order.
        let mut tasks = self
            .tasks
            .lock()
            .map_err(|_| IntentError::runtime_error("Task registry poisoned"))?;
        tasks.enforce(Instant::now(), &self.retention);
        let mut inner = arcs
            .inner
            .lock()
            .map_err(|_| IntentError::runtime_error("Task inner mutex poisoned".to_string()))?;
        let result_value = match inner.state {
            TaskState::Completed => {
                let val = inner
                    .result
                    .take()
                    .map(|s| s.to_value())
                    .unwrap_or(Value::Unit);
                Value::ok(val)
            }
            TaskState::Failed | TaskState::Panicked => {
                let msg = inner
                    .error_msg
                    .take()
                    .unwrap_or_else(|| "Task failed".to_string());
                Value::err(Value::String(msg))
            }
            TaskState::Running => {
                unreachable!("await_task: task still Running after condvar loop")
            }
            // Another concurrent await_task call may have consumed the result
            // between our condvar wakeup and re-acquiring the inner lock.
            TaskState::Consumed => {
                return Err(IntentError::runtime_error(
                    "Task result already consumed by a concurrent await_task call".to_string(),
                ))
            }
            TaskState::Expired => {
                return Err(IntentError::runtime_error(
                    "Task handle expired while awaiting".to_string(),
                ))
            }
        };

        let outcome = inner.state;
        let completed = inner.completed_at.unwrap_or_else(Instant::now);
        inner.state = TaskState::Consumed;
        inner.result = None;
        inner.error_msg = None;
        tasks.retire(
            task_id,
            TaskState::Consumed,
            outcome,
            completed,
            Instant::now(),
            &self.retention,
        );

        Ok(result_value)
    }

    /// `try_await(handle)` — peek at task state without removing. Updates `last_checked_at`.
    /// Returns a map: `{ "status": "running"|"completed"|"failed"|"panicked"|"consumed"|"expired", "result": ... }`
    /// Recent tombstones return status maps; ancient evicted handles are unknown.
    fn try_await(&self, task_id: u64) -> Result<Value> {
        self.try_await_at(task_id, Instant::now())
    }

    fn try_await_at(&self, task_id: u64, now: Instant) -> Result<Value> {
        let mut tasks = self
            .tasks
            .lock()
            .map_err(|_| IntentError::runtime_error("Task registry poisoned"))?;
        tasks.enforce(now, &self.retention);
        tasks.touch(task_id, now);
        let inner_arc = match tasks.entries.get(&task_id) {
            Some(entry) => Arc::clone(&entry.inner),
            None => {
                let record = tasks
                    .history
                    .get(&task_id)
                    .ok_or_else(|| IntentError::runtime_error("Invalid or unknown task handle"))?;
                let status = if record.state == TaskState::Consumed {
                    "consumed"
                } else {
                    "expired"
                };
                return Ok(Value::Map(HashMap::from([
                    ("status".to_string(), Value::String(status.to_string())),
                    ("result".to_string(), Value::none()),
                ])));
            }
        };
        let inner = inner_arc
            .lock()
            .map_err(|_| IntentError::runtime_error("Task inner mutex poisoned"))?;
        let mut result_map = HashMap::new();

        let status_str = match inner.state {
            TaskState::Running => "running",
            TaskState::Completed => "completed",
            TaskState::Failed => "failed",
            TaskState::Panicked => "panicked",
            TaskState::Consumed => "consumed",
            TaskState::Expired => "expired",
        };
        result_map.insert("status".to_string(), Value::String(status_str.to_string()));

        match inner.state {
            TaskState::Completed => {
                let val = inner
                    .result
                    .as_ref()
                    .map(|s| s.to_value())
                    .unwrap_or(Value::Unit);
                result_map.insert("result".to_string(), Value::ok(val));
            }
            TaskState::Failed | TaskState::Panicked => {
                let msg = inner
                    .error_msg
                    .clone()
                    .unwrap_or_else(|| "Task error".to_string());
                result_map.insert("result".to_string(), Value::err(Value::String(msg)));
            }
            TaskState::Running | TaskState::Consumed | TaskState::Expired => {
                result_map.insert("result".to_string(), Value::none());
            }
        }

        Ok(Value::Map(result_map))
    }

    /// `cancel_task(handle)` — sets the cancellation flag only (cooperative).
    /// Does NOT force state to Cancelled. The task thread checks the flag at yield points.
    fn cancel_task(&self, task_id: u64) -> Result<Value> {
        // Lock → clone cancelled Arc → drop → set flag
        let cancelled_arc = {
            let tasks = match self.tasks.lock() {
                Ok(t) => t,
                Err(_) => {
                    return Err(IntentError::runtime_error(
                        "Task registry poisoned".to_string(),
                    ))
                }
            };
            match tasks.entries.get(&task_id) {
                Some(entry) => Arc::clone(&entry.cancelled),
                None => return Ok(Value::Bool(false)),
            }
        };
        cancelled_arc.cancel();
        Ok(Value::Bool(true))
    }

    // -------------------------------------------------------------------------
    // Schedules
    // -------------------------------------------------------------------------

    fn register_schedule(&self) -> Result<(u64, Arc<CancelToken>, Arc<AtomicBool>)> {
        let id = self.next_id();
        let cancelled = Arc::new(CancelToken::new());
        let tick_running = Arc::new(AtomicBool::new(false));
        let entry = ScheduleEntry {
            cancelled: Arc::clone(&cancelled),
        };
        let mut schedules = self
            .schedules
            .lock()
            .map_err(|_| IntentError::runtime_error("Schedule registry poisoned".to_string()))?;
        schedules.insert(id, entry);
        Ok((id, cancelled, tick_running))
    }

    fn cancel_schedule(&self, schedule_id: u64) -> bool {
        // Set flag AND remove from registry (rule 14)
        let mut schedules = match self.schedules.lock() {
            Ok(s) => s,
            Err(_) => return false,
        };
        if let Some(entry) = schedules.remove(&schedule_id) {
            entry.cancelled.cancel();
            true
        } else {
            false
        }
    }

    // -------------------------------------------------------------------------
    // Shutdown — cancel all tasks and schedules
    // -------------------------------------------------------------------------

    pub fn shutdown(&self) {
        // Cancel all tasks
        if let Ok(tasks) = self.tasks.lock() {
            for entry in tasks.entries.values() {
                entry.cancelled.cancel();
            }
        }
        // Cancel all schedules and remove them
        if let Ok(mut schedules) = self.schedules.lock() {
            for entry in schedules.values() {
                entry.cancelled.cancel();
            }
            schedules.clear();
        }
        // Close all channels (remove them)
        if let Ok(mut channels) = self.channels.lock() {
            channels.clear();
        }
    }
}

/// The single global concurrency runtime.
pub static RUNTIME: LazyLock<ConcurrencyRuntime> = LazyLock::new(ConcurrencyRuntime::for_process);

/// Read the reaper interval from NTNT_TASK_REAP_INTERVAL env var (seconds), default 300s (5 min).
fn reap_interval() -> Duration {
    std::env::var("NTNT_TASK_REAP_INTERVAL")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or(Duration::from_secs(300))
}

/// Read the task removal TTL from NTNT_TASK_REMOVAL_TTL env var (seconds).
/// Compatibility override for compact tombstones, measured from consumption or
/// expiration. It does not extend result-payload lifetime. Default: 86400s (24h).
fn task_removal_ttl() -> Duration {
    std::env::var("NTNT_TASK_REMOVAL_TTL")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or(Duration::from_secs(86400)) // 24 hours of compact history
}

/// Stack for task threads, in bytes. NTNT_TASK_STACK overrides it (testing aid).
pub(crate) fn task_stack_size() -> usize {
    std::env::var("NTNT_TASK_STACK")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(TASK_STACK_SIZE)
}

/// Default stack for task threads. Large enough that a task reaches the
/// interpreter's recursion limit and gets a normal error, instead of
/// overflowing the thread stack and aborting the whole process.
const TASK_STACK_SIZE: usize = 16 * 1024 * 1024;

const DEFAULT_MAX_TASKS: u64 = 1024;

/// Process-wide task limit, including delayed tasks and job workers.
fn max_tasks() -> u64 {
    std::env::var("NTNT_MAX_TASKS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(DEFAULT_MAX_TASKS)
}

/// Starts a dedicated reaper thread that periodically cleans up expired tasks.
/// Spawned exactly once via `LazyLock`.
static REAPER_STARTED: LazyLock<()> = LazyLock::new(|| {
    let interval = reap_interval();
    thread::spawn(move || loop {
        thread::sleep(interval);
        RUNTIME.reap_expired_tasks();
        RUNTIME.reap_disconnected_channels();
    });
});

// =============================================================================
// Handle value helpers
// =============================================================================

#[cfg(test)]
fn create_handle_value(kind: &str, id: u64) -> Value {
    match kind {
        "Task" => Value::TaskHandle(id),
        "Schedule" => Value::ScheduleHandle(id),
        // Channel handles are created via RUNTIME.create_channel() which returns (tx, rx) pair.
        // TxChannelHandle requires a live sender Arc — can't be manufactured from id alone.
        _ => unreachable!("Unknown handle kind: {}", kind),
    }
}

fn get_handle_id(handle: &Value, expected_type: &str) -> Result<u64> {
    match (handle, expected_type) {
        (Value::TaskHandle(id), "Task") => Ok(*id),
        (Value::TxChannelHandle(id, _), "TxChannel") => Ok(*id),
        (Value::RxChannelHandle(rx), "RxChannel") => Ok(rx.0),
        (Value::ScheduleHandle(id), "Schedule") => Ok(*id),
        // Wrong handle type — helpful error messages
        (Value::TaskHandle(_), _) => Err(IntentError::type_error(format!(
            "Expected a {} handle, got a Task handle",
            expected_type
        ))),
        (Value::TxChannelHandle(_, _), _) => Err(IntentError::type_error(format!(
            "Expected a {} handle, got a TxChannel handle",
            expected_type
        ))),
        (Value::RxChannelHandle(_), _) => Err(IntentError::type_error(format!(
            "Expected a {} handle, got a RxChannel handle",
            expected_type
        ))),
        (Value::ScheduleHandle(_), _) => Err(IntentError::type_error(format!(
            "Expected a {} handle, got a Schedule handle",
            expected_type
        ))),
        _ => Err(IntentError::type_error(format!(
            "Expected a {} handle, got {}",
            expected_type,
            handle.type_name()
        ))),
    }
}

// =============================================================================
// Interval parsing
// =============================================================================

/// Parse a human-readable interval string like "5s", "1m", "500ms" into Duration.
fn parse_interval(s: &str) -> Result<Duration> {
    let s = s.trim();
    let err = |s| IntentError::runtime_error(format!("Invalid interval: {}", s));

    if let Some(num_str) = s.strip_suffix("ms") {
        let num: u64 = num_str.trim().parse().map_err(|_| err(s))?;
        Ok(Duration::from_millis(num))
    } else if let Some(num_str) = s.strip_suffix('s') {
        let num: u64 = num_str.trim().parse().map_err(|_| err(s))?;
        Ok(Duration::from_secs(num))
    } else if let Some(num_str) = s.strip_suffix('m') {
        let num: u64 = num_str.trim().parse().map_err(|_| err(s))?;
        Ok(Duration::from_secs(num * 60))
    } else if let Some(num_str) = s.strip_suffix('h') {
        let num: u64 = num_str.trim().parse().map_err(|_| err(s))?;
        Ok(Duration::from_secs(num * 3600))
    } else {
        let num: u64 = s.parse().map_err(|_| {
            IntentError::runtime_error(format!(
                "Invalid interval: {}. Use '5s', '1m', '500ms', or '1h'",
                s
            ))
        })?;
        Ok(Duration::from_millis(num))
    }
}

// =============================================================================
// Capture helpers — serialize environment bindings for cross-thread use
// =============================================================================

/// Captured bindings for cross-thread transfer.
#[derive(Clone, Default)]
struct CapturedBindings {
    /// Serializable values (Int, Float, Bool, String, Array, Map, Struct, Enum)
    values: HashMap<String, SerializedValue>,
    /// Full NativeFunction identities — reconstructed directly in the child interpreter.
    native_fns: Vec<CapturedNativeFn>,
    /// Interpreter-context builtins (filter, template, ...), by fn pointer.
    context_fns: Vec<CapturedContextFn>,
    /// Enum constructors are immutable metadata, not runtime-local closures.
    enum_constructors: Vec<CapturedEnumConstructor>,
}

/// Everything a task needs, as plain data that can cross threads: the
/// scopes the task body and its helper functions resolve names in, holding
/// only the bindings actually referenced, and the scope the body runs in.
#[derive(Clone)]
struct TaskCapture {
    scopes: Vec<CapturedScope>,
    body_scope: usize,
    context: TaskContext,
}

/// One source scope, copied. `parent` indexes `TaskCapture::scopes`; the
/// outermost copied scope hangs off the child interpreter's global scope.
#[derive(Clone, Default)]
struct CapturedScope {
    parent: Option<usize>,
    bindings: CapturedBindings,
    /// Names declared `let mut` in the source scope.
    mutable: HashSet<String>,
    functions: Vec<CapturedFunction>,
}

/// A user-defined function, as its AST plus the copied scope it closes over.
#[derive(Clone)]
struct CapturedFunction {
    binding_name: String,
    name: String,
    params: Vec<crate::ast::Parameter>,
    body: crate::ast::Block,
    contract: Option<crate::interpreter::FunctionContract>,
    type_params: Vec<crate::ast::TypeParam>,
    closure_scope: usize,
}

/// Snapshot of a NativeFunction — enough to reconstruct Value::NativeFunction
/// without ambiguous name-based module lookup.
#[derive(Clone)]
struct CapturedNativeFn {
    binding_name: String, // the variable name in user code (may be an alias)
    fn_name: String,      // the canonical function name
    arity: usize,
    max_arity: usize,
    requires: Option<crate::interpreter::RuntimeCapability>,
    func: fn(&[Value]) -> Result<Value>,
}

/// Snapshot of a ContextFunction (a plain fn pointer, so Send).
#[derive(Clone)]
struct CapturedContextFn {
    binding_name: String,
    fn_name: String,
    arity: usize,
    max_arity: usize,
    requires: Option<crate::interpreter::RuntimeCapability>,
    func: crate::interpreter::ContextFn,
}

#[derive(Clone)]
struct CapturedEnumConstructor {
    binding_name: String,
    enum_name: String,
    variant: String,
    arity: usize,
}

// =============================================================================
// Shared helpers for spawn/after/schedule
// =============================================================================

fn free_variables(body: &crate::ast::Block) -> HashSet<String> {
    let mut referenced = HashSet::new();
    let mut bound = HashSet::new();
    collect_free_vars(&body.statements, &mut referenced, &mut bound);
    referenced
}

fn collect_free_vars(
    statements: &[crate::ast::Statement],
    referenced: &mut HashSet<String>,
    bound: &mut HashSet<String>,
) {
    use crate::ast::{ServerDirective, Statement};

    for stmt in statements {
        match stmt {
            Statement::Let {
                name,
                value,
                pattern,
                otherwise,
                ..
            } => {
                if let Some(value) = value {
                    collect_free_vars_expr(value, referenced, bound);
                }

                if let Some(otherwise) = otherwise {
                    let mut otherwise_bound = bound.clone();
                    otherwise_bound.insert("err".to_string());
                    collect_free_vars(&otherwise.statements, referenced, &mut otherwise_bound);
                }

                if let Some(pattern) = pattern {
                    bound.extend(names_bound_by_pattern(pattern));
                } else {
                    bound.insert(name.clone());
                }
            }
            Statement::Function {
                name,
                params,
                body,
                contract,
                ..
            } => {
                bound.insert(name.clone());

                let (requires, ensures) = contract
                    .as_ref()
                    .map(|c| (c.requires.as_slice(), c.ensures.as_slice()))
                    .unwrap_or_default();
                let needed = function_free_variables(params, body, requires, ensures);
                referenced.extend(needed.into_iter().filter(|name| !bound.contains(name)));
            }
            Statement::Expression(expr) => collect_free_vars_expr(expr, referenced, bound),
            Statement::Return {
                value: Some(expr),
                otherwise,
            } => {
                collect_free_vars_expr(expr, referenced, bound);
                if let Some(block) = otherwise {
                    let mut otherwise_bound = bound.clone();
                    otherwise_bound.insert("err".to_string());
                    collect_free_vars(&block.statements, referenced, &mut otherwise_bound);
                }
            }
            Statement::If {
                condition,
                then_branch,
                else_branch,
            } => {
                collect_free_vars_expr(condition, referenced, bound);

                let mut then_bound = bound.clone();
                collect_free_vars(&then_branch.statements, referenced, &mut then_bound);

                if let Some(else_branch) = else_branch {
                    let mut else_bound = bound.clone();
                    collect_free_vars(&else_branch.statements, referenced, &mut else_bound);
                }
            }
            Statement::While { condition, body } => {
                collect_free_vars_expr(condition, referenced, bound);
                let mut body_bound = bound.clone();
                collect_free_vars(&body.statements, referenced, &mut body_bound);
            }
            Statement::ForIn {
                variable,
                pattern,
                iterable,
                body,
            } => {
                collect_free_vars_expr(iterable, referenced, bound);
                let mut body_bound = bound.clone();
                if let Some(pattern) = pattern {
                    body_bound.extend(names_bound_by_pattern(pattern));
                } else {
                    body_bound.insert(variable.clone());
                }
                collect_free_vars(&body.statements, referenced, &mut body_bound);
            }
            Statement::Loop { body } => {
                let mut body_bound = bound.clone();
                collect_free_vars(&body.statements, referenced, &mut body_bound);
            }
            Statement::Defer(expr) => collect_free_vars_expr(expr, referenced, bound),
            Statement::Intent { target, .. } => {
                collect_free_vars(std::slice::from_ref(target.as_ref()), referenced, bound);
            }
            Statement::Impl {
                methods,
                invariants,
                ..
            } => {
                for method in methods {
                    collect_free_vars(std::slice::from_ref(method), referenced, bound);
                }
                for invariant in invariants {
                    collect_free_vars_expr(invariant, referenced, bound);
                }
            }
            Statement::Module { body, .. } => collect_free_vars(body, referenced, bound),
            Statement::Export { statement, .. } => {
                if let Some(statement) = statement {
                    collect_free_vars(std::slice::from_ref(statement.as_ref()), referenced, bound);
                }
            }
            Statement::Import { items, alias, .. } => {
                if let Some(alias) = alias {
                    bound.insert(alias.clone());
                } else {
                    for item in items {
                        bound.insert(item.alias.clone().unwrap_or_else(|| item.name.clone()));
                    }
                }
            }
            Statement::Server {
                port,
                directives,
                routes,
                groups,
            } => {
                collect_free_vars_expr(port, referenced, bound);
                for directive in directives {
                    match directive {
                        ServerDirective::Cors(expr) | ServerDirective::Middleware(expr) => {
                            collect_free_vars_expr(expr, referenced, bound);
                        }
                        ServerDirective::Static { .. } => {}
                    }
                }
                for route in routes {
                    collect_free_vars_expr(&route.handler, referenced, bound);
                }
                collect_free_vars_server_groups(groups, referenced, bound);
            }
            Statement::Job {
                options,
                perform_params,
                perform_body,
                on_failure,
                ..
            } => {
                for (_, expr) in options {
                    collect_free_vars_expr(expr, referenced, bound);
                }

                let mut perform_bound = bound.clone();
                bind_parameter_defaults_and_names(perform_params, referenced, &mut perform_bound);
                let mut perform_body_bound = perform_bound.clone();
                collect_free_vars(
                    &perform_body.statements,
                    referenced,
                    &mut perform_body_bound,
                );

                if let Some((failure_params, failure_body)) = on_failure {
                    let mut failure_bound = bound.clone();
                    bind_parameter_defaults_and_names(
                        failure_params,
                        referenced,
                        &mut failure_bound,
                    );
                    let mut failure_body_bound = failure_bound.clone();
                    collect_free_vars(
                        &failure_body.statements,
                        referenced,
                        &mut failure_body_bound,
                    );
                }
            }
            Statement::Located { stmt, .. } => {
                collect_free_vars(std::slice::from_ref(stmt.as_ref()), referenced, bound);
            }
            Statement::Enum { name, variants, .. } => {
                bound.insert(name.clone());
                for variant in variants {
                    bound.insert(variant.name.clone());
                }
            }
            Statement::Return {
                value: None,
                otherwise: _,
            }
            | Statement::Break
            | Statement::Continue
            | Statement::Use { .. }
            | Statement::TypeAlias { .. }
            | Statement::Struct { .. }
            | Statement::Trait { .. } => {}
        }
    }
}

fn collect_free_vars_expr(
    expr: &crate::ast::Expression,
    referenced: &mut HashSet<String>,
    bound: &HashSet<String>,
) {
    use crate::ast::{Expression, StringPart};

    match expr {
        Expression::Identifier(name) => {
            if !bound.contains(name) {
                referenced.insert(name.clone());
            }
        }
        Expression::Call {
            function,
            arguments,
        } => {
            // The interpreter evaluates old(expr) without looking up a binding
            // named old. Its argument still has the usual capture dependencies.
            if !matches!(function.as_ref(), Expression::Identifier(name)
                if name == "old" && arguments.len() == 1)
            {
                collect_free_vars_expr(function, referenced, bound);
            }
            for arg in arguments {
                collect_free_vars_expr(arg, referenced, bound);
            }
        }
        Expression::MethodCall {
            object,
            method,
            arguments,
        } => {
            collect_free_vars_expr(object, referenced, bound);
            if !bound.contains(method) {
                referenced.insert(method.clone());
            }
            for arg in arguments {
                collect_free_vars_expr(arg, referenced, bound);
            }
        }
        Expression::Binary { left, right, .. } => {
            collect_free_vars_expr(left, referenced, bound);
            collect_free_vars_expr(right, referenced, bound);
        }
        Expression::Unary { operand, .. } => {
            collect_free_vars_expr(operand, referenced, bound);
        }
        Expression::FieldAccess { object, .. } => {
            collect_free_vars_expr(object, referenced, bound);
        }
        Expression::Index { object, index } => {
            collect_free_vars_expr(object, referenced, bound);
            collect_free_vars_expr(index, referenced, bound);
        }
        Expression::Array(items) => {
            for item in items {
                collect_free_vars_expr(item, referenced, bound);
            }
        }
        Expression::MapLiteral(pairs) => {
            for (key, value) in pairs {
                collect_free_vars_expr(key, referenced, bound);
                collect_free_vars_expr(value, referenced, bound);
            }
        }
        Expression::Range { start, end, .. } => {
            collect_free_vars_expr(start, referenced, bound);
            collect_free_vars_expr(end, referenced, bound);
        }
        Expression::InterpolatedString(parts) => {
            for part in parts {
                if let StringPart::Expr(expr) = part {
                    collect_free_vars_expr(expr, referenced, bound);
                }
            }
        }
        Expression::TemplateString(parts) => {
            collect_free_vars_template_parts(parts, referenced, bound);
        }
        Expression::StructLiteral { fields, .. } => {
            for (_, value) in fields {
                collect_free_vars_expr(value, referenced, bound);
            }
        }
        Expression::EnumVariant { arguments, .. } => {
            for arg in arguments {
                collect_free_vars_expr(arg, referenced, bound);
            }
        }
        Expression::Lambda { params, body } => {
            let mut lambda_bound = bound.clone();
            bind_parameter_defaults_and_names(params, referenced, &mut lambda_bound);
            let mut body_bound = lambda_bound.clone();
            collect_free_vars(&body.statements, referenced, &mut body_bound);
        }
        Expression::Block(block) => {
            let mut block_bound = bound.clone();
            collect_free_vars(&block.statements, referenced, &mut block_bound);
        }
        Expression::IfExpr {
            condition,
            then_branch,
            else_branch,
        } => {
            collect_free_vars_expr(condition, referenced, bound);
            collect_free_vars_expr(then_branch, referenced, bound);
            collect_free_vars_expr(else_branch, referenced, bound);
        }
        Expression::Match { scrutinee, arms } => {
            collect_free_vars_expr(scrutinee, referenced, bound);
            for arm in arms {
                let mut arm_bound = bound.clone();
                arm_bound.extend(names_bound_by_pattern(&arm.pattern));
                if let Some(guard) = &arm.guard {
                    collect_free_vars_expr(guard, referenced, &arm_bound);
                }
                collect_free_vars_expr(&arm.body, referenced, &arm_bound);
            }
        }
        Expression::Assign { target, value } => {
            collect_free_vars_expr(target, referenced, bound);
            collect_free_vars_expr(value, referenced, bound);
        }
        Expression::Await(inner) | Expression::Try(inner) => {
            collect_free_vars_expr(inner, referenced, bound);
        }
        Expression::TryCatch { body } => {
            let mut body_bound = bound.clone();
            collect_free_vars(&body.statements, referenced, &mut body_bound);
        }
        Expression::Integer(_)
        | Expression::Float(_)
        | Expression::String(_)
        | Expression::Bool(_)
        | Expression::Unit => {}
    }
}

fn collect_free_vars_template_parts(
    parts: &[crate::ast::TemplatePart],
    referenced: &mut HashSet<String>,
    bound: &HashSet<String>,
) {
    use crate::ast::TemplatePart;

    for part in parts {
        match part {
            TemplatePart::Literal(_) => {}
            TemplatePart::Expr(expr) | TemplatePart::RawExpr(expr) => {
                collect_free_vars_expr(expr, referenced, bound);
            }
            TemplatePart::FilteredExpr { expr, filters }
            | TemplatePart::RawFilteredExpr { expr, filters } => {
                collect_free_vars_expr(expr, referenced, bound);
                for filter in filters {
                    for arg in &filter.args {
                        collect_free_vars_expr(arg, referenced, bound);
                    }
                }
            }
            TemplatePart::ForLoop {
                var,
                iterable,
                body,
                empty_body,
            } => {
                collect_free_vars_expr(iterable, referenced, bound);

                let mut body_bound = bound.clone();
                body_bound.insert(var.clone());
                for implicit in [
                    "@index", "@index1", "@first", "@last", "@length", "@even", "@odd",
                ] {
                    body_bound.insert(implicit.to_string());
                }
                collect_free_vars_template_parts(body, referenced, &body_bound);

                let empty_bound = bound.clone();
                collect_free_vars_template_parts(empty_body, referenced, &empty_bound);
            }
            TemplatePart::IfBlock {
                condition,
                then_parts,
                elif_chains,
                else_parts,
            } => {
                collect_free_vars_expr(condition, referenced, bound);
                collect_free_vars_template_parts(then_parts, referenced, bound);
                for (elif_cond, elif_body) in elif_chains {
                    collect_free_vars_expr(elif_cond, referenced, bound);
                    collect_free_vars_template_parts(elif_body, referenced, bound);
                }
                collect_free_vars_template_parts(else_parts, referenced, bound);
            }
            TemplatePart::Partial { data_expr, .. } => {
                if let Some(data_expr) = data_expr {
                    collect_free_vars_expr(data_expr, referenced, bound);
                }
            }
        }
    }
}

fn collect_free_vars_server_groups(
    groups: &[crate::ast::ServerGroup],
    referenced: &mut HashSet<String>,
    bound: &HashSet<String>,
) {
    for group in groups {
        for middleware in &group.middleware {
            collect_free_vars_expr(middleware, referenced, bound);
        }
        for route in &group.routes {
            collect_free_vars_expr(&route.handler, referenced, bound);
        }
        collect_free_vars_server_groups(&group.groups, referenced, bound);
    }
}

fn bind_parameter_defaults_and_names(
    params: &[crate::ast::Parameter],
    referenced: &mut HashSet<String>,
    bound: &mut HashSet<String>,
) {
    for param in params {
        if let Some(default) = &param.default {
            collect_free_vars_expr(default, referenced, bound);
        }
        bound.extend(names_bound_by_parameter(param));
    }
}

fn names_bound_by_parameter(param: &crate::ast::Parameter) -> HashSet<String> {
    if let Some(pattern) = &param.pattern {
        names_bound_by_pattern(pattern)
    } else {
        HashSet::from([param.name.clone()])
    }
}

fn names_bound_by_pattern(pattern: &crate::ast::Pattern) -> HashSet<String> {
    use crate::ast::Pattern;

    match pattern {
        Pattern::Variable(name) => HashSet::from([name.clone()]),
        Pattern::Wildcard | Pattern::Literal(_) => HashSet::new(),
        Pattern::Array { elements, rest } => {
            let mut names: HashSet<String> =
                elements.iter().flat_map(names_bound_by_pattern).collect();
            if let Some(rest) = rest {
                names.insert(rest.clone());
            }
            names
        }
        Pattern::Map { fields, rest } => {
            let mut names: HashSet<String> = fields
                .iter()
                .flat_map(|(_, pattern)| names_bound_by_pattern(pattern))
                .collect();
            if let Some(rest) = rest {
                names.insert(rest.clone());
            }
            names
        }
        Pattern::Struct { fields, .. } => fields
            .iter()
            .flat_map(|(_, pattern)| names_bound_by_pattern(pattern))
            .collect(),
        Pattern::Variant { fields, .. } => fields
            .as_ref()
            .map(|fields| fields.iter().flat_map(names_bound_by_pattern).collect())
            .unwrap_or_default(),
        Pattern::Tuple(patterns) => patterns.iter().flat_map(names_bound_by_pattern).collect(),
    }
}

/// Validate a handler is a zero-parameter Function and capture everything it
/// needs as thread-safe data. Used by spawn(), after(), schedule(), and (through
/// spawn) parallel(), race() and gather().
fn validate_and_capture(caller: &str, handler: &Value) -> Result<(TaskCapture, crate::ast::Block)> {
    match handler {
        Value::Function {
            params,
            closure,
            body,
            contract,
            ..
        } => {
            if !params.is_empty() {
                return Err(IntentError::runtime_error(format!(
                    "{}() handler must be a zero-parameter function",
                    caller
                )));
            }
            if contract.is_some() {
                // The task runs a body. Calling the function checks its contract.
                return validate_and_capture(caller, &call_of(handler, None));
            }
            let mut builder = CaptureBuilder::default();
            let body_scope = builder.scope_index(closure);
            builder.capture_names(closure, &free_variables(body), &["task".to_string()]);
            if !builder.failures.is_empty() {
                return Err(IntentError::runtime_error(format!(
                    "Cannot capture runtime-local resources across task boundaries: {}. \
                     Captured values, and values used by helper functions the task calls, \
                     must support task serialization (Int, Float, Bool, String, Array, Map, \
                     Struct, Enum, or a function).",
                    builder.failures.join(", ")
                )));
            }
            Ok((
                TaskCapture {
                    scopes: builder.scopes,
                    body_scope,
                    context: TASK_CONTEXT.with(|cell| cell.borrow().clone()),
                },
                (**body).clone(),
            ))
        }
        _ => Err(IntentError::type_error(format!(
            "{}() requires a function",
            caller
        ))),
    }
}

/// Walks the names a task body uses, following user functions into the
/// scopes they close over, and copies only what is reached.
#[derive(Default)]
struct CaptureBuilder {
    scopes: Vec<CapturedScope>,
    /// Source scope pointer -> index in `scopes`.
    scope_ids: HashMap<usize, usize>,
    /// (scope index, name) pairs already captured or in progress.
    seen: HashSet<(usize, String)>,
    /// Dependency paths that cannot cross a task boundary.
    failures: Vec<String>,
    /// One name and a parent index per dependency, not cloned path prefixes.
    paths: Vec<CapturePath>,
}

struct CapturePath {
    parent: Option<usize>,
    name: String,
}

type EnvRc = std::rc::Rc<std::cell::RefCell<crate::interpreter::Environment>>;

impl CaptureBuilder {
    fn push_path(&mut self, parent: Option<usize>, name: &str) -> usize {
        let index = self.paths.len();
        self.paths.push(CapturePath {
            parent,
            name: name.to_string(),
        });
        index
    }

    /// Materialize a path only for a rejected value. Walk iteratively so the
    /// diagnostic for a deep chain also stays within the caller's stack.
    fn format_path(&self, mut index: usize) -> String {
        let mut names = Vec::new();
        loop {
            let node = &self.paths[index];
            names.push(node.name.as_str());
            match node.parent {
                Some(parent) => index = parent,
                None => break,
            }
        }
        names.reverse();
        names.join(" -> ")
    }

    /// Index of the copy of `env`, creating it (and its ancestors) if needed.
    /// Iterative, so a deep scope chain cannot overflow the caller's stack.
    fn scope_index(&mut self, env: &EnvRc) -> usize {
        // Collect the not-yet-copied scopes from `env` outward.
        let mut chain: Vec<EnvRc> = Vec::new();
        let mut current = Some(std::rc::Rc::clone(env));
        let mut parent_index = None;
        while let Some(scope) = current {
            let key = std::rc::Rc::as_ptr(&scope) as usize;
            if let Some(&index) = self.scope_ids.get(&key) {
                parent_index = Some(index);
                break;
            }
            current = scope.borrow().parent_env();
            chain.push(scope);
        }
        // Copy them outermost first, so each one's parent already exists.
        let mut index = parent_index;
        for scope in chain.into_iter().rev() {
            let new_index = self.scopes.len();
            self.scopes.push(CapturedScope {
                parent: index,
                ..CapturedScope::default()
            });
            self.scope_ids
                .insert(std::rc::Rc::as_ptr(&scope) as usize, new_index);
            index = Some(new_index);
        }
        index.expect("scope chain has at least one scope")
    }

    /// Capture every name in `names` as resolved from `env`, then everything
    /// the helper functions it reaches use, transitively. Uses an explicit
    /// work list rather than recursion, so a long chain of helpers cannot
    /// overflow the caller's stack. `path` is the chain of helpers that led
    /// to each name, for diagnostics.
    fn capture_names(&mut self, env: &EnvRc, names: &HashSet<String>, path: &[String]) {
        let mut root_path = None;
        for name in path {
            root_path = Some(self.push_path(root_path, name));
        }
        let mut pending: Vec<(EnvRc, HashSet<String>, Option<usize>)> =
            vec![(std::rc::Rc::clone(env), names.clone(), root_path)];
        while let Some((env, names, path)) = pending.pop() {
            let mut sorted: Vec<&String> = names.iter().collect();
            sorted.sort();
            for name in sorted {
                let Some((owner, value, mutable)) =
                    crate::interpreter::Environment::resolve_owned(&env, name)
                else {
                    // Unresolved here; the task reports it at runtime as before.
                    continue;
                };
                let scope = self.scope_index(&owner);
                if !self.seen.insert((scope, name.clone())) {
                    continue;
                }
                if mutable {
                    self.scopes[scope].mutable.insert(name.clone());
                }
                let here = self.push_path(path, name);
                match value {
                    Value::EnumConstructor {
                        enum_name,
                        variant,
                        arity,
                    } => {
                        self.scopes[scope].bindings.enum_constructors.push(
                            CapturedEnumConstructor {
                                binding_name: name.clone(),
                                enum_name,
                                variant,
                                arity,
                            },
                        );
                    }
                    Value::NativeFunction {
                        name: fn_name,
                        arity,
                        max_arity,
                        func,
                        requires,
                    } => self.scopes[scope]
                        .bindings
                        .native_fns
                        .push(CapturedNativeFn {
                            binding_name: name.clone(),
                            fn_name,
                            arity,
                            max_arity,
                            requires,
                            func,
                        }),
                    Value::ContextFunction {
                        name: fn_name,
                        arity,
                        max_arity,
                        func,
                        requires,
                    } => self.scopes[scope]
                        .bindings
                        .context_fns
                        .push(CapturedContextFn {
                            binding_name: name.clone(),
                            fn_name,
                            arity,
                            max_arity,
                            requires,
                            func,
                        }),
                    Value::Function {
                        name: fn_name,
                        params,
                        body,
                        closure,
                        contract,
                        type_params,
                    } => {
                        let closure_scope = self.scope_index(&closure);
                        let (requires, ensures) = contract
                            .as_ref()
                            .map(|c| (c.requires.as_slice(), c.ensures.as_slice()))
                            .unwrap_or_default();
                        let needed = function_free_variables(&params, &body, requires, ensures);
                        self.scopes[scope].functions.push(CapturedFunction {
                            binding_name: name.clone(),
                            name: fn_name,
                            // Owned copies: an Rc can't cross to the task's thread.
                            params: std::rc::Rc::unwrap_or_clone(params),
                            body: std::rc::Rc::unwrap_or_clone(body),
                            contract: contract.map(std::rc::Rc::unwrap_or_clone),
                            type_params: std::rc::Rc::unwrap_or_clone(type_params),
                            closure_scope,
                        });
                        pending.push((closure.into_rc(), needed, Some(here)));
                    }
                    other => match SerializedValue::from_value(&other) {
                        Ok(serialized) => {
                            self.scopes[scope]
                                .bindings
                                .values
                                .insert(name.clone(), serialized);
                        }
                        Err(_) => self.failures.push(self.format_path(here)),
                    },
                }
            }
        }
    }
}

/// Names a function reads from outside itself: free variables of its
/// parameter defaults, contract clauses and body.
fn function_free_variables(
    params: &[crate::ast::Parameter],
    body: &crate::ast::Block,
    requires: &[crate::ast::ContractCondition],
    ensures: &[crate::ast::ContractCondition],
) -> HashSet<String> {
    let mut referenced = HashSet::new();
    let mut bound = HashSet::new();
    bind_parameter_defaults_and_names(params, &mut referenced, &mut bound);
    for clause in requires {
        collect_free_vars_expr(&clause.expression, &mut referenced, &bound);
    }
    for clause in ensures {
        collect_old_free_vars(&clause.expression, &mut referenced, &bound);
    }
    let mut body_bound = bound.clone();
    collect_free_vars(&body.statements, &mut referenced, &mut body_bound);
    bind_postcondition_prefix(&body.statements, &mut bound);
    bound.insert("result".to_string());
    for clause in ensures {
        collect_free_vars_expr(&clause.expression, &mut referenced, &bound);
    }
    referenced
}

// Only bindings established before every possible early exit can hide an
// outer postcondition dependency. Branch/block locals do not survive into
// the callee scope where ensures runs. Keep this a conservative prefix,
// not a second full-body scan (which would also revisit nested functions).
fn bind_postcondition_prefix(statements: &[crate::ast::Statement], bound: &mut HashSet<String>) {
    use crate::ast::Statement;

    for statement in statements {
        let mut statement = statement;
        while let Statement::Located { stmt, .. } = statement {
            statement = stmt;
        }
        match statement {
            Statement::Let {
                name,
                value,
                pattern,
                otherwise,
                ..
            } if otherwise.is_none() && !value.as_ref().is_some_and(expression_may_return) => {
                if let Some(pattern) = pattern {
                    bound.extend(names_bound_by_pattern(pattern));
                } else {
                    bound.insert(name.clone());
                }
            }
            Statement::Function { name, .. } => {
                bound.insert(name.clone());
            }
            Statement::Enum { name, variants, .. } => {
                bound.insert(name.clone());
                bound.extend(variants.iter().map(|variant| variant.name.clone()));
            }
            Statement::Expression(expr) if !expression_may_return(expr) => {}
            Statement::Defer(_) => {}
            _ => break,
        }
    }
}

// Calls consume their own function returns; control-flow expressions and
// ? can instead return from this callee before its let binding exists.
fn expression_may_return(expr: &crate::ast::Expression) -> bool {
    use crate::ast::{Expression, StringPart};

    match expr {
        Expression::Integer(_)
        | Expression::Float(_)
        | Expression::String(_)
        | Expression::Bool(_)
        | Expression::Unit
        | Expression::Identifier(_)
        | Expression::Lambda { .. } => false,
        Expression::Binary { left, right, .. } => {
            expression_may_return(left) || expression_may_return(right)
        }
        Expression::Unary { operand, .. } => expression_may_return(operand),
        Expression::Call {
            function,
            arguments,
        } => expression_may_return(function) || arguments.iter().any(expression_may_return),
        Expression::MethodCall {
            object, arguments, ..
        } => expression_may_return(object) || arguments.iter().any(expression_may_return),
        Expression::FieldAccess { object, .. } => expression_may_return(object),
        Expression::Index { object, index } => {
            expression_may_return(object) || expression_may_return(index)
        }
        Expression::Array(items)
        | Expression::EnumVariant {
            arguments: items, ..
        } => items.iter().any(expression_may_return),
        Expression::MapLiteral(pairs) => pairs
            .iter()
            .any(|(key, value)| expression_may_return(key) || expression_may_return(value)),
        Expression::StructLiteral { fields, .. } => {
            fields.iter().any(|(_, value)| expression_may_return(value))
        }
        Expression::Range { start, end, .. } => {
            expression_may_return(start) || expression_may_return(end)
        }
        Expression::InterpolatedString(parts) => parts
            .iter()
            .any(|part| matches!(part, StringPart::Expr(expr) if expression_may_return(expr))),
        Expression::Assign { target, value } => {
            expression_may_return(target) || expression_may_return(value)
        }
        _ => true,
    }
}

// Match Interpreter::extract_old_calls: old() arguments read the entry
// scope, even when a body-local declaration shadows the same name later.
fn collect_old_free_vars(
    expr: &crate::ast::Expression,
    referenced: &mut HashSet<String>,
    bound: &HashSet<String>,
) {
    use crate::ast::Expression;

    match expr {
        Expression::Call {
            function,
            arguments,
        } => {
            if matches!(function.as_ref(), Expression::Identifier(name) if name == "old")
                && arguments.len() == 1
            {
                collect_free_vars_expr(&arguments[0], referenced, bound);
            }
            for argument in arguments {
                collect_old_free_vars(argument, referenced, bound);
            }
        }
        Expression::Binary { left, right, .. } => {
            collect_old_free_vars(left, referenced, bound);
            collect_old_free_vars(right, referenced, bound);
        }
        Expression::Unary { operand, .. } => {
            collect_old_free_vars(operand, referenced, bound);
        }
        _ => {}
    }
}

/// Rebuild a captured task's scopes in `interp`, returning them in capture
/// order. The outermost copied scope hangs off the interpreter's own global
/// scope, so builtins stay reachable.
fn rebuild_scopes(
    interp: &mut crate::interpreter::Interpreter,
    capture: &TaskCapture,
) -> Vec<EnvRc> {
    use crate::interpreter::Environment;
    use std::rc::Rc;

    let global = interp.snapshot_env();
    let mut envs: Vec<EnvRc> = Vec::with_capacity(capture.scopes.len());
    for scope in &capture.scopes {
        let parent = scope
            .parent
            .map(|i| Rc::clone(&envs[i]))
            .unwrap_or_else(|| Rc::clone(&global));
        envs.push(Environment::shared(Environment::with_parent(parent)));
    }
    for (scope, env) in capture.scopes.iter().zip(&envs) {
        let mut env = env.borrow_mut();
        let mut define = |name: &String, value: Value| {
            if scope.mutable.contains(name) {
                env.define_mutable(name.clone(), value);
            } else {
                env.define(name.clone(), value);
            }
        };
        for (name, value) in &scope.bindings.values {
            define(name, value.to_value());
        }
        for cap in &scope.bindings.native_fns {
            define(
                &cap.binding_name,
                Value::NativeFunction {
                    name: cap.fn_name.clone(),
                    arity: cap.arity,
                    max_arity: cap.max_arity,
                    requires: cap.requires,
                    func: cap.func,
                },
            );
        }
        for cap in &scope.bindings.context_fns {
            define(
                &cap.binding_name,
                Value::ContextFunction {
                    name: cap.fn_name.clone(),
                    arity: cap.arity,
                    max_arity: cap.max_arity,
                    requires: cap.requires,
                    func: cap.func,
                },
            );
        }
        for cap in &scope.bindings.enum_constructors {
            define(
                &cap.binding_name,
                Value::EnumConstructor {
                    enum_name: cap.enum_name.clone(),
                    variant: cap.variant.clone(),
                    arity: cap.arity,
                },
            );
        }
        for f in &scope.functions {
            define(
                &f.binding_name,
                Value::Function {
                    name: f.name.clone(),
                    params: std::rc::Rc::new(f.params.clone()),
                    body: std::rc::Rc::new(f.body.clone()),
                    closure: Rc::clone(&envs[f.closure_scope]).into(),
                    contract: f.contract.clone().map(std::rc::Rc::new),
                    type_params: std::rc::Rc::new(f.type_params.clone()),
                },
            );
        }
    }
    envs
}

/// Publish completion with registry accounting, then release thread-local cancellation ownership.
pub(crate) fn finalize_task(
    task_id: u64,
    result: std::result::Result<Result<Value>, Box<dyn std::any::Any + Send>>,
    inner_arc: &Arc<Mutex<TaskInner>>,
    completed_notify: &Arc<(Mutex<bool>, Condvar)>,
) {
    RUNTIME.finish_task(task_id, result, inner_arc, completed_notify, Instant::now());
    CURRENT_CANCEL_TOKEN.with(|cell| {
        *cell.borrow_mut() = None;
    });
}

/// Run a captured task in a fresh interpreter. Used inside catch_unwind in task threads.
fn run_in_fresh_interpreter(capture: &TaskCapture, body: &crate::ast::Block) -> Result<Value> {
    run_task_body(capture, body, None).0
}

/// Own rebuilt scopes until normal return or panic unwind. Clearing bindings
/// breaks their helper/function cycles, including captured channel senders.
struct TaskScopeCleanup(Vec<EnvRc>);

impl Drop for TaskScopeCleanup {
    fn drop(&mut self) {
        for env in &self.0 {
            env.borrow_mut().tear_down();
        }
    }
}

/// Runs the task and also returns weak handles to its rebuilt scopes, so
/// tests can check they are freed once the task finishes.
fn run_task_body(
    capture: &TaskCapture,
    body: &crate::ast::Block,
    gather: Option<&GatherState>,
) -> (
    Result<Value>,
    Vec<std::rc::Weak<std::cell::RefCell<crate::interpreter::Environment>>>,
) {
    let mut interp = crate::interpreter::Interpreter::new();
    interp.set_task_context(
        capture.context.invariants.clone(),
        capture.context.script.clone(),
    );
    let _body = crate::stdlib::body_values::BodyScope::enter(capture.context.body_len);
    let scopes = TaskScopeCleanup(rebuild_scopes(&mut interp, capture));
    let global = interp.snapshot_env();
    interp.restore_env(std::rc::Rc::clone(&scopes.0[capture.body_scope]));
    let unit = crate::stdlib::unit_of_work::UnitOfWork::enter("task".into());
    // A registered child can still be waiting to enter its callback.
    let result = gather
        .map_or(Ok(()), |group| {
            check_cancellation()?;
            group.check_open()
        })
        .and_then(|()| interp.eval_block(body))
        .map(|value| match value {
            Value::Return(value) => *value,
            value => value,
        });
    drop(unit);
    interp.restore_env(global);
    // The guard runs here and on unwind, before the outer task panic handler.
    let weak = scopes.0.iter().map(std::rc::Rc::downgrade).collect();
    (result, weak)
}

// =============================================================================
// Public API functions (called from NativeFunction dispatch)
// =============================================================================

// --- Channels ---

fn concurrent_channel() -> Result<Value> {
    let (tx, rx) = RUNTIME.create_channel()?;
    Ok(Value::array(vec![tx, rx]))
}

fn concurrent_send(ch: &Value, value: &Value) -> Result<Value> {
    // Only TxChannelHandle has the sender capability
    let sender_arc = match ch {
        Value::TxChannelHandle(_, cs) => cs
            .0
            .downcast_ref::<crossbeam::Sender<SerializedValue>>()
            .ok_or_else(|| {
                IntentError::runtime_error(
                    "Internal: TxChannelHandle contains unexpected sender type".to_string(),
                )
            })?,
        Value::RxChannelHandle(_) => {
            return Err(IntentError::type_error(
                "send() requires a TxChannel handle (the first element of channel()). Got RxChannel — you may have passed the wrong end of the channel.".to_string(),
            ))
        }
        other => {
            return Err(IntentError::type_error(format!(
                "send() requires a TxChannel handle, got {}",
                other.type_name()
            )))
        }
    };
    // Process handles are runtime-local references and cannot cross channel boundaries.
    if matches!(
        value,
        Value::TaskHandle(_)
            | Value::ProcessHandle(_)
            | Value::TcpListener(_)
            | Value::TcpStream(_)
            | Value::TcpReader(_)
            | Value::ProbeHandle(_)
            | Value::TempFile(_)
            | Value::TempDir(_)
            | Value::TxChannelHandle(_, _)
            | Value::RxChannelHandle(_)
            | Value::ScheduleHandle(_)
            | Value::Broadcast(_)
    ) {
        return Err(IntentError::type_error(
            "Handles (Task, Process, TCP, TxChannel, RxChannel, Schedule, Broadcast) cannot be sent through channels"
                .to_string(),
        ));
    }
    // Broadcast is task-capturable but never a channel payload, even nested.
    if contains_broadcast(value) {
        return Err(IntentError::type_error(
            "Broadcast handles cannot be sent through channels, including inside arrays, maps or structs"
                .to_string(),
        ));
    }
    let serialized = SerializedValue::from_value(value)?;
    Ok(Value::Bool(sender_arc.send(serialized).is_ok()))
}

fn contains_broadcast(value: &Value) -> bool {
    match value {
        Value::Broadcast(_) => true,
        Value::Array(items) => items
            .dense_values()
            .is_some_and(|v| v.iter().any(contains_broadcast)),
        Value::Map(map) => map.values().any(contains_broadcast),
        Value::Struct { fields, .. } => fields.values().any(contains_broadcast),
        Value::EnumValue { values, .. } => values.iter().any(contains_broadcast),
        _ => false,
    }
}

fn concurrent_recv(ch: &Value) -> Result<Value> {
    let id = get_handle_id(ch, "RxChannel")?;
    RUNTIME.recv(id)
}

fn concurrent_recv_timeout(ch: &Value, timeout_ms: i64) -> Result<Value> {
    let id = get_handle_id(ch, "RxChannel")?;
    RUNTIME.recv_timeout(id, timeout_ms)
}

fn concurrent_try_recv(ch: &Value) -> Result<Value> {
    let id = get_handle_id(ch, "RxChannel")?;
    RUNTIME.try_recv(id)
}

fn concurrent_close(ch: &Value) -> Result<Value> {
    let id = get_handle_id(ch, "RxChannel")?;
    Ok(Value::Bool(RUNTIME.close_channel(id)))
}

// --- Tasks ---

fn concurrent_spawn(handler: &Value) -> Result<Value> {
    concurrent_spawn_kind(handler, TaskKind::Spawn)
}

fn concurrent_spawn_kind(handler: &Value, kind: TaskKind) -> Result<Value> {
    concurrent_spawn_then("spawn", handler, kind, None, || {})
}

/// `caller` is the function the app called, for errors. `finished` runs on the
/// task's thread once its result can be collected.
fn concurrent_spawn_then(
    caller: &str,
    handler: &Value,
    kind: TaskKind,
    gather: Option<Arc<GatherState>>,
    finished: impl FnOnce() + Send + 'static,
) -> Result<Value> {
    RUNTIME.try_reap_expired_tasks();
    RUNTIME.check_task_limit()?;
    let (captured, body) = validate_and_capture(caller, handler)?;

    let cancelled = Arc::new(CancelToken::new());
    let task_id = RUNTIME.register_child(Arc::clone(&cancelled), kind, gather.clone())?;
    let start_guard = TaskStartGuard::new(&RUNTIME, task_id);
    // Safe: task_id was just returned by register_task(), so it must exist in the registry
    let arcs = RUNTIME
        .get_task_arcs(task_id)?
        .expect("task just registered must exist");

    thread::Builder::new()
        .stack_size(task_stack_size())
        .spawn(move || {
            CURRENT_CANCEL_TOKEN.with(|cell| {
                *cell.borrow_mut() = Some(cancelled);
            });
            let result = catch_unwind(AssertUnwindSafe(|| {
                RUNTIME.mark_task_started(task_id);
                run_task_body(&captured, &body, gather.as_deref()).0
            }));
            finalize_task(task_id, result, &arcs.inner, &arcs.completed_notify);
            #[cfg(test)]
            if let Some(gate) = structured_tests::BEFORE_NOTIFY.take() {
                gate();
            }
            finished();
        })
        .map_err(|e| IntentError::runtime_error(format!("Failed to spawn task thread: {e}")))?;
    start_guard.commit();

    Ok(Value::TaskHandle(task_id))
}

fn concurrent_await_task(handle: &Value) -> Result<Value> {
    let id = get_handle_id(handle, "Task")?;
    RUNTIME.await_task(id)
}

fn concurrent_try_await(handle: &Value) -> Result<Value> {
    let id = get_handle_id(handle, "Task")?;
    RUNTIME.try_await(id)
}

fn concurrent_cancel_task(handle: &Value) -> Result<Value> {
    let id = get_handle_id(handle, "Task")?;
    RUNTIME.cancel_task(id)
}

/// Extract the inner Err from Ok(Err(msg)) → Some(Err(msg)), else None
fn extract_inner_err(val: &Value) -> Option<Value> {
    if let Value::EnumValue {
        enum_name,
        variant,
        values,
    } = val
    {
        if enum_name == "Result" && variant == "Ok" {
            if let Some(inner) = values.first() {
                if matches!(inner, Value::EnumValue { enum_name, variant, .. }
                    if enum_name == "Result" && variant == "Err")
                {
                    return Some(inner.clone());
                }
            }
        }
    }
    None
}

/// Check if a task result represents a failure — either a crash (outer Err from await_task)
/// or a returned error (Ok(Err(...)) from a task that completed but returned an Err value).
/// This matches user expectations: parallel cancels if fetch() fails, not just if the task panics.
fn is_task_failure(val: &Value) -> bool {
    match val {
        // Outer Err: task crashed/panicked
        Value::EnumValue {
            enum_name, variant, ..
        } if enum_name == "Result" && variant == "Err" => true,
        // Ok(Err(...)): task completed but returned an error
        Value::EnumValue {
            enum_name,
            variant,
            values,
        } if enum_name == "Result" && variant == "Ok" => values.first().is_some_and(|inner| {
            matches!(inner, Value::EnumValue { enum_name, variant, .. }
                if enum_name == "Result" && variant == "Err")
        }),
        _ => false,
    }
}

// --- parallel/race/gather ---

impl StructuredTasks<'_> {
    /// Start one child for each function. The receiver gets the position of
    /// each child as it finishes. The guard owns every child from the first
    /// successful registration onward: all exit paths cancel and forget the
    /// uncollected ones without joining them.
    fn start(
        &mut self,
        caller: &str,
        fns: &crate::interpreter::Array,
    ) -> Result<crossbeam::Receiver<usize>> {
        let (sender, finished) = crossbeam::unbounded();
        for f in fns {
            self.start_one(caller, f, &sender, None)?;
        }
        Ok(finished)
    }

    fn start_one(
        &mut self,
        caller: &str,
        f: &Value,
        sender: &crossbeam::Sender<usize>,
        gather: Option<Arc<GatherState>>,
    ) -> Result<()> {
        let (index, sender) = (self.handles.len(), sender.clone());
        self.handles.push(concurrent_spawn_then(
            caller,
            f,
            TaskKind::Ephemeral,
            gather,
            move || {
                let _ = sender.send(index);
            },
        )?);
        Ok(())
    }

    /// The next child to finish, and its result.
    fn next(&self, finished: &crossbeam::Receiver<usize>) -> Result<(usize, Value)> {
        let index = Self::next_index(finished)?;
        Ok((index, concurrent_await_task(&self.handles[index])?))
    }

    fn next_index(finished: &crossbeam::Receiver<usize>) -> Result<usize> {
        loop {
            check_cancellation()?;
            match finished.recv_timeout(Duration::from_millis(50)) {
                Ok(index) => return Ok(index),
                Err(crossbeam::RecvTimeoutError::Timeout) => {}
                Err(crossbeam::RecvTimeoutError::Disconnected) => {
                    return Err(IntentError::runtime_error("A task ended without a result"))
                }
            }
        }
    }
}

fn concurrent_parallel(fns_val: &Value) -> Result<Value> {
    let fns = match fns_val {
        Value::Array(arr) => arr,
        _ => {
            return Err(IntentError::type_error(
                "parallel() requires an array of functions".to_string(),
            ))
        }
    };

    if fns.is_empty() {
        return Ok(Value::array(vec![]));
    }

    let mut children = StructuredTasks {
        runtime: &RUNTIME,
        handles: Vec::with_capacity(fns.len()),
    };
    let finished = children.start("parallel", fns)?;

    // Collect each as it finishes, so a failure ends the call at once wherever
    // it is in the list.
    let mut results = vec![Value::Unit; fns.len()];
    for _ in fns {
        let (index, result) = children.next(&finished)?;
        if is_task_failure(&result) {
            // Ok(Err(msg)) → return Err(msg), outer Err → return as-is
            return Ok(extract_inner_err(&result).unwrap_or(result));
        }
        results[index] = result;
    }

    Ok(Value::array(results))
}

/// How many items `gather(items, handler)` runs at once unless told otherwise.
const GATHER_LIMIT: usize = 8;

fn concurrent_gather(args: &[Value]) -> Result<Value> {
    let Value::Array(items) = &args[0] else {
        return Err(IntentError::type_error(format!(
            "gather() requires a list, got {}",
            args[0].type_name()
        )));
    };
    let (handler, options) = match &args[1..] {
        [] => (None, None),
        [options @ Value::Map(_)] => (None, Some(options)),
        [handler] => (Some(handler), None),
        [handler, options, ..] => (Some(handler), Some(options)),
    };
    if let Some(handler) = handler {
        require_one_parameter(handler)?;
    }
    let limit = match options.map(gather_limit).transpose()?.flatten() {
        Some(limit) => limit,
        None if handler.is_some() => GATHER_LIMIT,
        None => items.len(),
    };

    let group = Arc::new(GatherState {
        parent: CURRENT_CANCEL_TOKEN.with(|token| token.borrow().clone()),
        first_failure: OnceLock::new(),
    });
    let mut children = StructuredTasks {
        runtime: &RUNTIME,
        handles: Vec::new(),
    };
    let result = group.collect(&mut children, items, handler, limit);
    // Read the original failure while the guard still owns all uncollected
    // children. A later notification or a failed capture must not replace it.
    if let Some(&id) = group.first_failure.get() {
        return RUNTIME.await_task(id).map(without_ok);
    }
    result
}

struct GatherState {
    parent: Option<Arc<CancelToken>>,
    first_failure: OnceLock<u64>,
}

impl GatherState {
    fn check_open(&self) -> Result<()> {
        if self.parent.as_ref().is_some_and(|p| p.is_cancelled())
            || self.first_failure.get().is_some()
        {
            return Err(IntentError::runtime_error("Task cancelled"));
        }
        Ok(())
    }

    fn collect(
        self: &Arc<Self>,
        children: &mut StructuredTasks<'_>,
        items: &crate::interpreter::Array,
        handler: Option<&Value>,
        limit: usize,
    ) -> Result<Value> {
        let (sender, finished) = crossbeam::unbounded();
        let mut sender = Some(sender);
        let mut results = Vec::new();
        for done in 0..items.len() {
            if let Some(tx) = &sender {
                // Each completion frees one place in the window. Don't expand a
                // packed input into result slots for work we never admit.
                while results.len() < items.len() && results.len() - done < limit {
                    self.check_open()?;
                    let item = &items[results.len()];
                    let task = match handler {
                        Some(handler) => call_of(handler, Some(item)),
                        None => item.clone(),
                    };
                    children.start_one("gather", &task, tx, Some(Arc::clone(self)))?;
                    results.push(Value::Unit);
                }
                if results.len() == items.len() {
                    // Only the children can send further notifications.
                    sender = None;
                }
            }
            let index = StructuredTasks::next_index(&finished)?;
            // Notification order need not match publication order. Never
            // consume a failure here: the caller collects the first one.
            self.check_open()?;
            let result = concurrent_await_task(&children.handles[index])?;
            results[index] = without_ok(without_ok(result));
        }
        Ok(Value::array(results))
    }
}

fn without_ok(value: Value) -> Value {
    match value {
        Value::EnumValue {
            enum_name,
            variant,
            mut values,
        } if enum_name == "Result" && variant == "Ok" => values.pop().unwrap_or(Value::Unit),
        other => other,
    }
}

fn gather_limit(options: &Value) -> Result<Option<usize>> {
    let Value::Map(options) = options else {
        return Err(IntentError::type_error(format!(
            "gather() options must be a map, got {}",
            options.type_name()
        )));
    };
    if let Some(key) = options.keys().find(|key| *key != "limit") {
        return Err(IntentError::type_error(format!(
            "gather() has no option \"{key}\". It takes \"limit\""
        )));
    }
    match options.get("limit") {
        None => Ok(None),
        Some(Value::Int(n)) if *n > 0 => Ok(Some(usize::try_from(*n).unwrap_or(usize::MAX))),
        Some(other) => Err(IntentError::type_error(format!(
            "gather() limit must be a whole number above 0, got {other}"
        ))),
    }
}

fn require_one_parameter(handler: &Value) -> Result<()> {
    let accepts = match handler {
        Value::Function { params, .. } => {
            let required = params.iter().filter(|p| p.default.is_none()).count();
            !params.is_empty() && required <= 1
        }
        Value::NativeFunction {
            arity, max_arity, ..
        }
        | Value::ContextFunction {
            arity, max_arity, ..
        } => *max_arity == 0 || (*arity <= 1 && *max_arity >= 1),
        _ => false,
    };
    if accepts {
        return Ok(());
    }
    Err(IntentError::type_error(
        "gather() needs a function that takes one item, as in gather(items, fn(item) { ... })",
    ))
}

/// A task that calls `handler`, with `item` if there is one. It is an ordinary
/// call, so defaults, destructuring and contracts work as they do anywhere else.
fn call_of(handler: &Value, item: Option<&Value>) -> Value {
    use crate::ast::{Block, Expression, Statement};
    use crate::interpreter::Environment;
    use std::rc::Rc;

    let mut scope = Environment::new();
    scope.define("handler".to_string(), handler.clone());
    if let Some(item) = item {
        scope.define("item".to_string(), item.clone());
    }
    let name = |name: &str| Expression::Identifier(name.to_string());
    let call = Expression::Call {
        function: Box::new(name("handler")),
        arguments: item.map(|_| name("item")).into_iter().collect(),
    };
    Value::Function {
        name: "gather".to_string(),
        params: Rc::new(vec![]),
        body: Rc::new(Block {
            statements: vec![Statement::Expression(call)],
        }),
        closure: Environment::shared(scope).into(),
        contract: None,
        type_params: Rc::new(vec![]),
    }
}

fn concurrent_race(fns_val: &Value) -> Result<Value> {
    let fns = match fns_val {
        Value::Array(arr) => arr,
        _ => {
            return Err(IntentError::type_error(
                "race() requires an array of functions".to_string(),
            ))
        }
    };

    if fns.is_empty() {
        return Err(IntentError::runtime_error(
            "race() requires at least one function".to_string(),
        ));
    }

    let mut children = StructuredTasks {
        runtime: &RUNTIME,
        handles: Vec::with_capacity(fns.len()),
    };
    let finished = children.start("race", fns)?;

    let mut last_error = None;
    for _ in fns {
        let (_, result) = children.next(&finished)?;
        if !is_task_failure(&result) {
            return Ok(result);
        }
        last_error = Some(extract_inner_err(&result).unwrap_or(result));
    }

    Ok(last_error
        .unwrap_or_else(|| Value::err(Value::String("All race participants failed".to_string()))))
}

// --- sleep_ms (cancellation-aware) ---

thread_local! {
    static SKIP_SLEEPS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Make `sleep()` and `sleep_ms()` return at once on this thread. HTTP setup
/// that runs again uses this after a listener that failed in the main worker:
/// what the app waited for has already happened.
pub(crate) fn skip_sleeps(skip: bool) {
    SKIP_SLEEPS.set(skip);
}

pub(crate) fn sleeps_skipped() -> bool {
    SKIP_SLEEPS.get()
}

/// sleep_ms(ms) — cancellation-aware sleep. Uses CancelToken::wait_timeout for instant wakeup.
fn concurrent_sleep_ms(ms: i64) -> Result<Value> {
    if ms <= 0 || sleeps_skipped() {
        return Ok(Value::Unit);
    }
    check_cancellation()?;
    if sleep_cancellable(Duration::from_millis(ms as u64)) {
        return Err(IntentError::runtime_error("Task cancelled".to_string()));
    }
    Ok(Value::Unit)
}

// --- after(delay, handler) ---

fn concurrent_after(delay: &Value, handler: &Value) -> Result<Value> {
    RUNTIME.try_reap_expired_tasks();
    RUNTIME.check_task_limit()?;

    let delay_duration = match delay {
        Value::Int(ms) => {
            if *ms <= 0 {
                return Err(IntentError::runtime_error(
                    "after() delay must be positive".to_string(),
                ));
            }
            Duration::from_millis(*ms as u64)
        }
        Value::String(s) => parse_interval(s)?,
        _ => {
            return Err(IntentError::type_error(
                "after() delay must be an Int (milliseconds) or a String interval (e.g. '5s')"
                    .to_string(),
            ))
        }
    };

    let (captured, body) = validate_and_capture("after", handler)?;
    #[cfg(test)]
    let clock = timer_tests::NEXT.take();

    let cancelled = Arc::new(CancelToken::new());
    let task_id = RUNTIME.register_task_kind(Arc::clone(&cancelled), TaskKind::After)?;
    let start_guard = TaskStartGuard::new(&RUNTIME, task_id);
    // Safe: task_id was just returned by register_task(), so it must exist in the registry
    let arcs = RUNTIME
        .get_task_arcs(task_id)?
        .expect("task just registered must exist");

    thread::Builder::new()
        .stack_size(task_stack_size())
        .spawn(move || {
            CURRENT_CANCEL_TOKEN.with(|cell| {
                *cell.borrow_mut() = Some(Arc::clone(&cancelled));
            });

            // Cancellation-aware delay — instant wakeup via CancelToken::wait_timeout
            #[cfg(test)]
            let delay_duration = timer_tests::remaining(clock.as_ref(), delay_duration);
            let cancelled_during_delay = sleep_cancellable(delay_duration);

            let result = if cancelled_during_delay {
                Ok(Err(IntentError::runtime_error(
                    "Task cancelled".to_string(),
                )))
            } else {
                catch_unwind(AssertUnwindSafe(|| {
                    RUNTIME.mark_task_started(task_id);
                    run_in_fresh_interpreter(&captured, &body)
                }))
            };
            finalize_task(task_id, result, &arcs.inner, &arcs.completed_notify);
        })
        .map_err(|e| IntentError::runtime_error(format!("Failed to spawn task thread: {e}")))?;
    start_guard.commit();

    Ok(Value::TaskHandle(task_id))
}

// --- schedule(interval, handler) ---

// A blocked stderr must not hold a tick open or keep its captures alive.
// Share one lazy writer across schedules and queue only non-sensitive fields.
fn warn_schedule_contract(schedule_id: u64, line: usize) {
    static WARNINGS: LazyLock<Option<crossbeam::Sender<(u64, usize)>>> = LazyLock::new(|| {
        let (tx, rx) = crossbeam::bounded(64);
        thread::Builder::new()
            .name("ntnt-schedule-warnings".into())
            .spawn(move || {
                use std::io::Write;
                for (id, line) in rx {
                    let location = if line == 0 {
                        String::new()
                    } else {
                        format!(" at line {line}")
                    };
                    let _ = writeln!(
                        std::io::stderr(),
                        "[WARN] schedule {id}: contract violation{location}"
                    );
                }
            })
            .ok()?;
        Some(tx)
    });
    // Best effort: never block or retry a warning if the sink falls behind.
    if let Some(sender) = &*WARNINGS {
        let _ = sender.try_send((schedule_id, line));
    }
}

fn concurrent_schedule(interval: &Value, handler: &Value) -> Result<Value> {
    let interval_duration = match interval {
        Value::Int(ms) => {
            if *ms <= 0 {
                return Err(IntentError::runtime_error(
                    "schedule() interval must be positive and non-zero".to_string(),
                ));
            }
            Duration::from_millis(*ms as u64)
        }
        Value::String(s) => {
            let d = parse_interval(s)?;
            if d.is_zero() {
                return Err(IntentError::runtime_error(
                    "schedule() interval must be non-zero".to_string(),
                ));
            }
            d
        }
        _ => {
            return Err(IntentError::type_error(
                "schedule() interval must be an Int (milliseconds) or a String (e.g. '5s')"
                    .to_string(),
            ))
        }
    };

    let (captured, body) = validate_and_capture("schedule", handler)?;
    #[cfg(test)]
    let clock = timer_tests::NEXT.take();
    let (schedule_id, cancelled, tick_running) = RUNTIME.register_schedule()?;
    let start_guard = ScheduleStartGuard::new(&RUNTIME, schedule_id);

    thread::Builder::new()
        .spawn(move || {
            // Set cancel token so sleep_cancellable() works in this thread.
            CURRENT_CANCEL_TOKEN.with(|cell| {
                *cell.borrow_mut() = Some(Arc::clone(&cancelled));
            });

            let reported_contract = Arc::new(AtomicBool::new(false));
            loop {
                // Cancellation-aware interval sleep — instant wakeup via CancelToken::wait_timeout
                #[cfg(test)]
                let interval_duration = timer_tests::remaining(clock.as_ref(), interval_duration);
                if sleep_cancellable(interval_duration) {
                    return;
                }

                // Overlap prevention: skip if previous tick still running
                if tick_running
                    .compare_exchange(false, true, AtomicOrdering::AcqRel, AtomicOrdering::Acquire)
                    .is_err()
                {
                    continue;
                }

                let tick_captured = captured.clone();
                let tick_body = body.clone();
                let reported = Arc::clone(&reported_contract);
                let tick_running_clone = Arc::clone(&tick_running);
                let tick_cancelled = Arc::clone(&cancelled);

                // The callback, not the timer loop, evaluates NTNT helpers.
                thread::Builder::new()
                    .stack_size(task_stack_size())
                    .spawn(move || {
                        // Install cancel token so yield points (fetch, sleep_ms, recv)
                        // in tick bodies respect schedule cancellation.
                        CURRENT_CANCEL_TOKEN.with(|cell| {
                            *cell.borrow_mut() = Some(tick_cancelled);
                        });
                        let _result = catch_unwind(AssertUnwindSafe(|| {
                            if let Err(IntentError::ContractViolation { line, .. }) =
                                run_in_fresh_interpreter(&tick_captured, &tick_body)
                            {
                                // A bad contract can fire every millisecond.
                                if !reported.swap(true, AtomicOrdering::Relaxed) {
                                    warn_schedule_contract(schedule_id, line);
                                }
                            }
                        }));
                        CURRENT_CANCEL_TOKEN.with(|cell| {
                            *cell.borrow_mut() = None;
                        });
                        tick_running_clone.store(false, AtomicOrdering::Release);
                    })
                    .expect("Failed to spawn schedule tick thread");
            }
        })
        .map_err(|e| IntentError::runtime_error(format!("Failed to spawn schedule thread: {e}")))?;
    start_guard.commit();

    Ok(Value::ScheduleHandle(schedule_id))
}

fn concurrent_cancel_schedule(handle: &Value) -> Result<Value> {
    let id = get_handle_id(handle, "Schedule")?;
    Ok(Value::Bool(RUNTIME.cancel_schedule(id)))
}

// --- select(channels, timeout_ms?) ---

/// `select(channels, timeout_ms?)` — wait for the first value from any of the given channels.
/// Returns `{status: "ok", channel: <handle>, value: <received>}` on success,
/// `{status: "timeout"}` on timeout, `{status: "closed"}` if all channels are closed.
/// All return shapes include a `status` key for consistent pattern matching.
/// This is a cancellation yield point.
fn concurrent_select(args: &[Value]) -> Result<Value> {
    // Yield point: check cancellation
    check_cancellation()?;

    // Parse arguments: first is Array of ChannelHandles, second is optional timeout
    if args.is_empty() {
        return Err(IntentError::runtime_error(
            "select() requires at least one argument: an array of channel handles".to_string(),
        ));
    }

    let channels_arr = match &args[0] {
        Value::Array(arr) => arr,
        _ => {
            return Err(IntentError::type_error(
                "select() first argument must be an array of channel handles".to_string(),
            ))
        }
    };

    if channels_arr.is_empty() {
        return Err(IntentError::runtime_error(
            "select() requires at least one channel".to_string(),
        ));
    }

    // Extract channel IDs and get receiver clones
    let mut handles = Vec::with_capacity(channels_arr.len());
    let mut receivers = Vec::with_capacity(channels_arr.len());

    for (i, ch_val) in channels_arr.iter().enumerate() {
        let id = match ch_val {
            Value::RxChannelHandle(rx) => rx.0,
            Value::TxChannelHandle(_, _) => {
                return Err(IntentError::type_error(format!(
                    "select() channel at index {} is a TxChannel (sender). Pass RxChannel handles (the second element of channel()) to select().",
                    i
                )))
            }
            _ => {
                return Err(IntentError::type_error(format!(
                    "select() channel at index {} is not an RxChannel handle, got {}",
                    i,
                    ch_val.type_name()
                )))
            }
        };
        match RUNTIME.get_receiver_clone(id) {
            Some(rx) => {
                handles.push(ch_val);
                receivers.push(rx);
            }
            None => {
                // Channel already closed/removed — skip it
                // If all channels are closed, we'll detect that below
            }
        }
    }

    if receivers.is_empty() {
        // All channels are closed
        let mut result = HashMap::new();
        result.insert("status".to_string(), Value::String("closed".to_string()));
        return Ok(Value::Map(result));
    }

    // Parse optional timeout
    let timeout = if args.len() > 1 {
        match &args[1] {
            Value::Int(ms) => {
                if *ms <= 0 {
                    Some(Duration::from_millis(0))
                } else {
                    Some(Duration::from_millis(*ms as u64))
                }
            }
            Value::String(s) => Some(parse_interval(s)?),
            _ => {
                return Err(IntentError::type_error(
                    "select() timeout must be an Int (milliseconds) or a String interval"
                        .to_string(),
                ))
            }
        }
    } else {
        None // No timeout — block indefinitely
    };

    // Track which channels are still alive (not disconnected)
    let mut alive = vec![true; receivers.len()];

    // Wait with optional timeout, using 100ms slices for cancellation checks
    let deadline = timeout.map(|t| Instant::now() + t);

    loop {
        check_cancellation()?;

        // Check if all channels are dead
        if alive.iter().all(|a| !a) {
            let mut result = HashMap::new();
            result.insert("status".to_string(), Value::String("closed".to_string()));
            return Ok(Value::Map(result));
        }

        let remaining = match deadline {
            Some(dl) => {
                let rem = dl.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    // Timeout expired
                    let mut result = HashMap::new();
                    result.insert("status".to_string(), Value::String("timeout".to_string()));
                    return Ok(Value::Map(result));
                }
                rem.min(Duration::from_millis(100))
            }
            None => Duration::from_millis(100), // Check cancellation every 100ms
        };

        // Rebuild Select each iteration, skipping dead channels
        // Maps select index back to original receiver index
        let mut sel = crossbeam::Select::new();
        let mut sel_to_orig: Vec<usize> = Vec::new();
        for (i, rx) in receivers.iter().enumerate() {
            if alive[i] {
                sel.recv(rx);
                sel_to_orig.push(i);
            }
        }

        match sel.ready_timeout(remaining) {
            Ok(sel_index) => {
                let orig_index = sel_to_orig[sel_index];
                // A receiver is ready — try to receive from it
                match receivers[orig_index].try_recv() {
                    Ok(serialized) => {
                        let mut result = HashMap::new();
                        result.insert("status".to_string(), Value::String("ok".to_string()));
                        result.insert("channel".to_string(), handles[orig_index].clone());
                        result.insert("value".to_string(), serialized.to_value());
                        return Ok(Value::Map(result));
                    }
                    Err(crossbeam::TryRecvError::Empty) => {
                        // Spurious wakeup — retry
                        continue;
                    }
                    Err(crossbeam::TryRecvError::Disconnected) => {
                        // Mark this channel as dead so we skip it in future iterations
                        alive[orig_index] = false;
                        continue;
                    }
                }
            }
            Err(crossbeam::ReadyTimeoutError) => {
                // Timeout on this slice — loop back to check cancellation/deadline
                continue;
            }
        }
    }
}

// --- thread_count ---

fn concurrent_thread_count() -> Result<Value> {
    Ok(Value::Int(
        thread::available_parallelism()
            .map(|n| n.get() as i64)
            .unwrap_or(1),
    ))
}

// =============================================================================
// Module initialization
// =============================================================================

pub fn init() -> HashMap<String, Value> {
    // Start the periodic reaper thread (runs exactly once via LazyLock)
    LazyLock::force(&REAPER_STARTED);

    let mut module = HashMap::new();

    // @ntnt channel
    // @module std/concurrent
    // @module_description Structured concurrency: tasks, channels, schedules, and cooperative cancellation
    // @signature channel() -> [TxChannel, RxChannel]
    // Creates a new unbounded channel and returns a [sender, receiver] pair.
    //
    // The sender (TxChannel) and receiver (RxChannel) are separate handles —
    // exactly like Rust's own channels. Pass the TxChannel to whoever should
    // send; keep (or pass) the RxChannel to whoever should recv.
    //
    // Ownership semantics: when ALL TxChannel clones for a channel are dropped
    // (e.g. a spawned task exits before or after calling send()), the receiver
    // automatically sees Disconnected and recv() returns Unit. No sentinel
    // injection required — this is structural, not approximate.
    //
    // Channels are single-consumer: only one task should call recv() at a time.
    // @returns Array containing [TxChannel, RxChannel]
    // @see_also send, recv, close, select
    // @since v0.4.6
    // @example let [tx, rx] = channel() ~ "Create a channel for inter-task communication"
    // @example ~ "Pass tx to a spawned task; recv on rx disconnects naturally if task fails"
    //   let [tx, rx] = channel()
    //   let task = spawn(fn() { send(tx, "hello") })
    //   let msg = recv(rx)
    // @expected "hello"
    module.insert(
        "channel".to_string(),
        Value::NativeFunction {
            name: "channel".to_string(),
            arity: 0,
            max_arity: 0,
            requires: None,
            func: |_args| concurrent_channel(),
        },
    );

    // @ntnt send
    // @module std/concurrent
    // @signature send(tx: TxChannel, value: Any) -> Bool
    // Sends a value through a channel using the sender handle (first element of channel()).
    // Returns false if the receiver has been closed (crossbeam Disconnected).
    // Serializable types: Int, Float, Bool, String, Array, Map, Struct, Enum.
    // @param tx The TxChannel sender handle (first element of channel())
    // @param value The value to send (must be serializable)
    // @see_also channel, recv, recv_timeout
    // @since v0.4.6
    // @example send(tx, "hello") => true ~ "Send a string through the channel"
    module.insert(
        "send".to_string(),
        Value::NativeFunction {
            name: "send".to_string(),
            arity: 2,
            max_arity: 2,
            requires: None,
            func: |args| concurrent_send(&args[0], &args[1]),
        },
    );

    // @ntnt recv
    // @module std/concurrent
    // @signature recv(rx: RxChannel) -> Any
    // Receives a value from a channel. Blocks until a value is available.
    // Returns Unit if all senders have been dropped (Disconnected) or the receiver was closed.
    // This is a cancellation yield point: a cancelled task will exit here.
    // Single-consumer: the receiver lock is held for the blocking duration.
    // @param rx The RxChannel receiver handle (second element of channel())
    // @see_also channel, send, try_recv, recv_timeout
    // @since v0.4.6
    // @example let [tx, rx] = channel() ~ "Block until a value is received"
    // @example recv(rx)
    module.insert(
        "recv".to_string(),
        Value::NativeFunction {
            name: "recv".to_string(),
            arity: 1,
            max_arity: 1,
            requires: None,
            func: |args| concurrent_recv(&args[0]),
        },
    );

    // @ntnt recv_timeout
    // @module std/concurrent
    // @signature recv_timeout(rx: RxChannel, millis: Int) -> Option<Any>
    // Receives with timeout. Returns None if timeout expires or all senders disconnected.
    // Loops in ≤100ms slices checking cancellation between iterations.
    // This is a cancellation yield point.
    // @param rx The RxChannel receiver handle (second element of channel())
    // @param millis Timeout in milliseconds (negative values clamped to 0)
    // @see_also recv, try_recv
    // @since v0.4.6
    // @example let [tx, rx] = channel() ~ "Wait up to 5 seconds for a value"
    // @example recv_timeout(rx, 5000)
    module.insert(
        "recv_timeout".to_string(),
        Value::NativeFunction {
            name: "recv_timeout".to_string(),
            arity: 2,
            max_arity: 2,
            requires: None,
            func: |args| match &args[1] {
                Value::Int(ms) => concurrent_recv_timeout(&args[0], *ms),
                _ => Err(IntentError::type_error(
                    "recv_timeout requires (channel, int_millis)".to_string(),
                )),
            },
        },
    );

    // @ntnt try_recv
    // @module std/concurrent
    // @signature try_recv(rx: RxChannel) -> Option<Any>
    // Non-blocking receive. Returns None if no value is available or all senders disconnected.
    // @param rx The RxChannel receiver handle (second element of channel())
    // @see_also recv, recv_timeout
    // @since v0.4.6
    // @example let [tx, rx] = channel() ~ "Check for a value without blocking"
    // @example try_recv(rx)
    module.insert(
        "try_recv".to_string(),
        Value::NativeFunction {
            name: "try_recv".to_string(),
            arity: 1,
            max_arity: 1,
            requires: None,
            func: |args| concurrent_try_recv(&args[0]),
        },
    );

    // @ntnt close
    // @module std/concurrent
    // @signature close(rx: RxChannel) -> Bool
    // Closes a channel receiver by removing it from the registry. Once removed,
    // future send(tx, ...) returns false (crossbeam Disconnected). recv(rx) immediately
    // returns Unit since the id is no longer found. Returns true if existed, false otherwise.
    // @param rx The RxChannel receiver handle (second element of channel())
    // @see_also channel
    // @since v0.4.6
    // @example let [tx, rx] = channel() ~ "Close the receiver end"
    // @example close(rx) => true
    module.insert(
        "close".to_string(),
        Value::NativeFunction {
            name: "close".to_string(),
            arity: 1,
            max_arity: 1,
            requires: None,
            func: |args| concurrent_close(&args[0]),
        },
    );

    // @ntnt select
    // @module std/concurrent
    // @signature select(channels: Array<RxChannel>, timeout_ms?: Int | String) -> Map
    // Waits for the first available value from any of the given receiver handles.
    // Returns a map with "status": "ok", "channel" (the RxChannel that fired), and "value" (the received value).
    // On timeout: returns {"status": "timeout"}.
    // If all channels are closed/disconnected: returns {"status": "closed"}.
    // All return shapes include a "status" key for consistent pattern matching.
    // This is a cancellation yield point.
    // @param channels Array of RxChannel handles to wait on
    // @param timeout_ms Optional timeout in milliseconds (Int) or as a string interval
    // @returns Map with channel/value on success, or status on timeout/closed
    // @see_also channel, recv, recv_timeout
    // @since v0.4.6
    // @example let [tx_a, rx_a] = channel() ~ "Wait for first value from either channel"
    // @example let [tx_b, rx_b] = channel()
    // @example select([rx_a, rx_b])
    // @example select([rx_a, rx_b], 5000) ~ "Wait up to 5 seconds"
    module.insert(
        "select".to_string(),
        Value::NativeFunction {
            name: "select".to_string(),
            arity: 1,
            max_arity: 2,
            requires: None,
            func: concurrent_select,
        },
    );

    // @ntnt spawn
    // @module std/concurrent
    // @signature spawn(handler: Function) -> Task
    // Spawns a zero-parameter function as a background task. Returns a Task handle.
    // The handler's closure environment is serialized for cross-thread use.
    // Serializable capture types: Int, Float, Bool, String, Array, Map, Struct, Enum.
    // The handler must have zero parameters (including no defaults).
    // @param handler A zero-parameter function to run in the background
    // @returns Task handle for use with await_task, try_await, cancel_task
    // @see_also await_task, try_await, cancel_task
    // @since v0.4.6
    // @example spawn(fn() { 42 }) ~ "Spawn a background task"
    module.insert(
        "spawn".to_string(),
        Value::NativeFunction {
            name: "spawn".to_string(),
            arity: 1,
            max_arity: 1,
            requires: Some(RuntimeCapability::TaskSpawning),
            func: |args| concurrent_spawn(&args[0]),
        },
    );

    // @ntnt task_stats
    // @module std/concurrent
    // @signature task_stats() -> Map
    // Returns six process-local, nonnegative Int accounting fields in constant
    // time: active_tasks, tracked_tasks, retained_results, retained_result_bytes,
    // history_records, history_bytes. No IDs, payloads, errors or captures.
    // active_tasks counts slots reserved against NTNT_MAX_TASKS at registration,
    // including delayed tasks, job workers and unfinished structured children.
    // Completed tasks no longer occupy slots, even before the result is read.
    // tracked_tasks includes running and completed heavy entries (also structured
    // children), excluding compact history. retained_results counts unconsumed
    // public outcomes, including failures/panics, not structured child results.
    // Byte fields use existing estimated serialized/error and compact-history
    // accounting, not process RSS, captures, channels or caller-owned results.
    // Reads do not consume results, refresh inactivity, or trigger eviction;
    // policy cleanup remains the existing reaper/completion/observation behavior.
    // @returns Fixed six-key map of Int counts and estimated retained bytes
    // @see_also try_await, await_task
    // @since v0.5.6
    // @example len(task_stats()) => 6 ~ "Bounded accounting without task contents"
    module.insert(
        "task_stats".to_string(),
        Value::NativeFunction {
            name: "task_stats".to_string(),
            arity: 0,
            max_arity: 0,
            requires: None,
            func: |args| {
                if !args.is_empty() {
                    return Err(IntentError::ArityMismatch {
                        name: "task_stats".to_string(),
                        omit_source: false,
                        expected: "0".to_string(),
                        got: args.len(),
                        line: 0,
                    });
                }
                RUNTIME.task_stats()
            },
        },
    );

    // @ntnt await_task
    // @module std/concurrent
    // @signature await_task(task: Task) -> Result<Any, String>
    // Blocks until the task completes and consumes its result/error, releasing
    // the serialized payload and heavy registry entry. Returns Ok(value) on
    // success, Err(message) on failure or panic; the delivered value belongs to
    // the caller. A compact consumed record remains for try_await subject to
    // history age/count/byte limits. Invalid, expired or already-consumed handles
    // raise a runtime error.
    // @param task The task handle from spawn() or after()
    // @returns Result containing the task's return value or error message
    // @see_also spawn, try_await, cancel_task
    // @since v0.4.6
    // @example await_task(task) => Ok(42) ~ "Wait for task result"
    module.insert(
        "await_task".to_string(),
        Value::NativeFunction {
            name: "await_task".to_string(),
            arity: 1,
            max_arity: 1,
            requires: None,
            func: |args| concurrent_await_task(&args[0]),
        },
    );

    // @ntnt try_await
    // @module std/concurrent
    // @signature try_await(task: Task) -> Map
    // Non-blocking peek; does not consume an available result. Enforces retention
    // first, then refreshes available-result inactivity recency. Public results
    // have a one-hour inactivity, 100000-result and 128 MiB estimated-storage
    // budget. Consumed/expired records contain no payload and remain for at most
    // 24 hours after retirement, 100000 records or 64 MiB estimated metadata.
    // NTNT_TASK_REMOVAL_TTL overrides only history age. Pruned handles are unknown;
    // this process-local history disappears on restart.
    // Returns a map with "status" ("running", "completed", "failed", "panicked", "consumed", "expired")
    // and "result" (Ok(value), Err(message), or None if still running/consumed/expired).
    // @param task The task handle
    // @returns Map with status and result fields
    // @see_also spawn, await_task, cancel_task
    // @since v0.4.6
    // @example try_await(task) => {"status": "running", "result": None} ~ "Check task status"
    module.insert(
        "try_await".to_string(),
        Value::NativeFunction {
            name: "try_await".to_string(),
            arity: 1,
            max_arity: 1,
            requires: None,
            func: |args| concurrent_try_await(&args[0]),
        },
    );

    // @ntnt cancel_task
    // @module std/concurrent
    // @signature cancel_task(task: Task) -> Bool
    // Requests cooperative cancellation of a task. Sets the cancellation flag;
    // the task thread will exit at the next yield point (recv, recv_timeout,
    // sleep_ms, or fetch). Does NOT force immediate termination.
    // Returns true if the task existed, false otherwise.
    // @param task The task handle
    // @returns Bool indicating whether the cancellation was requested
    // @see_also spawn, await_task
    // @since v0.4.6
    // @example cancel_task(task) => true ~ "Cancel a running task"
    module.insert(
        "cancel_task".to_string(),
        Value::NativeFunction {
            name: "cancel_task".to_string(),
            arity: 1,
            max_arity: 1,
            requires: None,
            func: |args| concurrent_cancel_task(&args[0]),
        },
    );

    // @ntnt parallel
    // @module std/concurrent
    // @signature parallel(fns: Array<Function>) -> Array | Err
    // Runs all functions concurrently and returns results in input order.
    // The first failure (a crash or a returned Err) cancels the tasks still running and is returned at once.
    // Each result is wrapped in Ok, so a function that returns Ok(x) gives Ok(Ok(x)). Use gather() for plain values.
    // @param fns Array of zero-parameter functions to run
    // @returns Array of Ok values on success, or a single Err value on first failure
    // @see_also gather, race, spawn, await_task
    // @since v0.4.6
    // @example let [a, b] = parallel([fn() { 1 }, fn() { 2 }])
    module.insert(
        "parallel".to_string(),
        Value::NativeFunction {
            name: "parallel".to_string(),
            arity: 1,
            max_arity: 1,
            requires: Some(RuntimeCapability::TaskSpawning),
            func: |args| concurrent_parallel(&args[0]),
        },
    );

    // @ntnt gather
    // @module std/concurrent
    // @signature gather(fns: Array<Function>, options?: Map) -> Array | Err
    // @signature gather(items: Array, handler: Function, options?: Map) -> Array | Err
    // Runs tasks at the same time and returns their values in the order given.
    //
    // Pass a list of functions to run each one, or a list of items and a
    // function to run it once for each item. A function that returns Ok(x)
    // gives x. The first published child failure (a crash or a returned Err)
    // wins unless the caller observes cancellation while collecting results,
    // which raises Task cancelled instead. Either event stops waiting tasks
    // from starting. Cancellation cannot undo effects of running tasks.
    // Functions all run together unless "limit" is set. Items run 8 at a time
    // unless "limit" says otherwise. Every task counts toward NTNT_MAX_TASKS.
    // @param fns Array of zero-parameter functions to run
    // @param items Array of values to pass to handler, one per task
    // @param handler Function that takes one item
    // @param options Optional map with "limit", how many tasks may run at once
    // @returns Array of plain values, or a single Err value on first failure
    // @see_also parallel, race, spawn, await_task
    // @since v0.6.13
    // @example let [user, orders] = gather([fn() { get_user(id) }, fn() { get_orders(id) }]) ~ "Different tasks at once"
    // @example gather(urls, fn(url) { fetch(url) }, map { "limit": 5 }) ~ "One task per item, 5 at a time"
    // @error TypeError ~ "gather() needs a function that takes one item" fix: "Write gather(items, fn(item) { ... })"
    module.insert(
        "gather".to_string(),
        Value::NativeFunction {
            name: "gather".to_string(),
            arity: 1,
            max_arity: 3,
            requires: Some(RuntimeCapability::TaskSpawning),
            func: concurrent_gather,
        },
    );

    // @ntnt race
    // @module std/concurrent
    // @signature race(fns: Array<Function>) -> Result<Any, String>
    // Runs all functions concurrently and returns the first successful result.
    // Failed or panicked tasks are skipped; all remaining tasks are cancelled on success.
    // If all tasks fail, returns the last Err result.
    // @param fns Array of zero-parameter functions to race
    // @returns Result value from the first successful task
    // @see_also parallel, spawn, await_task, try_await
    // @since v0.4.6
    // @example race([fn() { primary() }, fn() { fallback() }])
    module.insert(
        "race".to_string(),
        Value::NativeFunction {
            name: "race".to_string(),
            arity: 1,
            max_arity: 1,
            requires: Some(RuntimeCapability::TaskSpawning),
            func: |args| concurrent_race(&args[0]),
        },
    );

    // @ntnt after
    // @module std/concurrent
    // @signature after(delay: Int | String, handler: Function) -> Task
    // Runs a zero-parameter handler function after a delay. Returns a Task handle.
    // Delay can be milliseconds (Int) or a human-readable string ("5s", "1m", "500ms").
    // The delay is cancellation-aware.
    // @param delay Delay in milliseconds (Int) or as a string interval
    // @param handler A zero-parameter function to run after the delay
    // @returns Task handle
    // @see_also spawn, await_task, schedule
    // @since v0.4.6
    // @example after(1000, fn() { print("delayed!") }) ~ "Run after 1 second"
    module.insert(
        "after".to_string(),
        Value::NativeFunction {
            name: "after".to_string(),
            arity: 2,
            max_arity: 2,
            requires: Some(RuntimeCapability::Scheduling),
            func: |args| concurrent_after(&args[0], &args[1]),
        },
    );

    // @ntnt schedule
    // @module std/concurrent
    // @signature schedule(interval: Int | String, handler: Function) -> Schedule
    // Runs a zero-parameter handler repeatedly at the given interval. Returns a Schedule handle.
    // Interval can be milliseconds (Int) or a string ("5s", "1m"). Zero intervals are rejected.
    // Each tick spawns a thread with catch_unwind; overlap prevention ensures a new tick
    // won't start until the previous one finishes. Panics in tick execution are caught
    // and logged — they don't kill the schedule. The first uncaught contract
    // violation per schedule queues a best-effort stderr warning with its
    // schedule ID and source line when known. Later ticks do not wait for it.
    // @param interval Interval in milliseconds (Int) or as a string
    // @param handler A zero-parameter function to run on each tick
    // @returns Schedule handle for use with cancel_schedule
    // @see_also cancel_schedule, after
    // @since v0.4.6
    // @example schedule(5000, fn() { print("tick") }) ~ "Run every 5 seconds"
    module.insert(
        "schedule".to_string(),
        Value::NativeFunction {
            name: "schedule".to_string(),
            arity: 2,
            max_arity: 2,
            requires: Some(RuntimeCapability::Scheduling),
            func: |args| concurrent_schedule(&args[0], &args[1]),
        },
    );

    // @ntnt cancel_schedule
    // @module std/concurrent
    // @signature cancel_schedule(schedule: Schedule) -> Bool
    // Cancels a scheduled task. Sets the cancellation flag and removes from registry.
    // Returns true if the schedule existed, false otherwise.
    // @param schedule The schedule handle from schedule()
    // @returns Bool indicating whether the schedule was cancelled
    // @see_also schedule
    // @since v0.4.6
    // @example cancel_schedule(sched) => true ~ "Cancel a scheduled task"
    module.insert(
        "cancel_schedule".to_string(),
        Value::NativeFunction {
            name: "cancel_schedule".to_string(),
            arity: 1,
            max_arity: 1,
            requires: None,
            func: |args| concurrent_cancel_schedule(&args[0]),
        },
    );

    // @ntnt sleep_ms
    // @module std/concurrent
    // @signature sleep_ms(ms: Int) -> Unit
    // Pauses execution for the specified number of milliseconds. A task with a
    // pending cancellation exits at a positive sleep_ms() call. Cancelling a
    // sleeping task wakes it without waiting for the sleep to finish.
    // Note: sleep() from std/time is NOT cancellation-aware — use this for spawned tasks.
    // @param ms Duration to sleep in milliseconds
    // @since v0.4.6
    // @example sleep_ms(1000) ~ "Sleep for 1 second (cancellation-aware)"
    module.insert(
        "sleep_ms".to_string(),
        Value::NativeFunction {
            name: "sleep_ms".to_string(),
            arity: 1,
            max_arity: 1,
            requires: None,
            func: |args| match &args[0] {
                Value::Int(ms) => concurrent_sleep_ms(*ms),
                _ => Err(IntentError::type_error(
                    "sleep_ms requires an integer".to_string(),
                )),
            },
        },
    );

    // @ntnt broadcast
    // @module std/concurrent
    // @signature broadcast(name: String, options?: Map) -> Broadcast
    // Get or create a named, process-local fan-out bus for Server-Sent Events.
    //
    // All HTTP workers and in-process tasks share buses by name. The returned
    // handle is the authority to publish and subscribe; a client-supplied string
    // is not. Unused buses are freed. Options: `capacity` (Int 1-1024, default
    // 64) is the number of recent events a slow subscriber may fall behind before
    // it is disconnected. Not shared across OS processes. The process topic
    // limit defaults to 256 and is configurable with listen(..., map { "realtime": ... }).
    // @param name 1-128 characters of [A-Za-z0-9._:-]
    // @param options Optional map with `capacity`
    // @returns A Broadcast handle
    // @see_also publish, sse
    // @since v0.6.0
    // @example broadcast("metrics") => <broadcast metrics> ~ "Create or get a bus"
    module.insert(
        "broadcast".to_string(),
        Value::NativeFunction {
            name: "broadcast".to_string(),
            arity: 1,
            max_arity: 2,
            requires: None,
            func: crate::stdlib::realtime::broadcast_value,
        },
    );

    // @ntnt publish
    // @module std/concurrent
    // @signature publish(bus: Broadcast, value: Any, options?: Map) -> Result<Unit, String>
    // Publish a JSON-compatible value to every current subscriber of a bus.
    //
    // The value is validated and encoded once, then shared by all subscribers.
    // Never waits for clients. Zero subscribers is a successful no-op (no replay
    // is stored). Options: `event` (String) and `id` (String or Int) become SSE
    // `event:`/`id:` fields. Err for Secret values, functions, handles, NaN,
    // an oversized encoded frame (64 KiB default), or an exhausted process
    // payload budget (32 MiB default). Configure these with listen's `realtime`
    // map; limits also apply with zero subscribers and inside concurrent tasks.
    // @param bus A Broadcast from broadcast()
    // @param value JSON-compatible data
    // @param options Optional map with `event` and `id`
    // @returns Ok(()) once queued for subscribers; not proof of delivery
    // @see_also broadcast, sse
    // @since v0.6.0
    // @example publish(bus, map { "cpu": 42 }, map { "event": "metrics" }) => Ok(()) ~ "Publish a named event"
    module.insert(
        "publish".to_string(),
        Value::NativeFunction {
            name: "publish".to_string(),
            arity: 2,
            max_arity: 3,
            requires: None,
            func: crate::stdlib::realtime::publish_value,
        },
    );

    // @ntnt thread_count
    // @module std/concurrent
    // @signature thread_count() -> Int
    // Returns the number of available CPU threads. Useful for sizing parallel work.
    // @since v0.4.6
    // @example thread_count() => 8 ~ "Number of CPU threads"
    module.insert(
        "thread_count".to_string(),
        Value::NativeFunction {
            name: "thread_count".to_string(),
            arity: 0,
            max_arity: 0,
            requires: None,
            func: |_args| concurrent_thread_count(),
        },
    );

    module
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::{
        BinaryOp, Block, Expression, MatchArm, Parameter, Pattern, Statement, StringPart,
        TemplateFilter, TemplatePart,
    };
    use std::cell::RefCell;
    use std::collections::HashSet;
    use std::rc::Rc;

    fn ids(names: &[&str]) -> HashSet<String> {
        names.iter().map(|name| (*name).to_string()).collect()
    }

    fn no_param_function(body: Block) -> Value {
        Value::Function {
            name: "handler".to_string(),
            params: vec![].into(),
            body: body.into(),
            closure: Rc::new(RefCell::new(crate::interpreter::Environment::new())).into(),
            contract: None,
            type_params: vec![].into(),
        }
    }

    #[test]
    fn serialized_values_reject_secrets_across_task_and_channel_boundaries() {
        let canary = "concurrent-secret-canary";
        let value = Value::Map(HashMap::from([(
            "token".to_string(),
            Value::Secret(
                crate::interpreter::SecretValue::new("CONCURRENT_SECRET", canary)
                    .expect("valid secret"),
            ),
        )]));

        let error = SerializedValue::from_value(&value)
            .expect_err("task and channel serialization must reject secrets");
        assert!(!error.to_string().contains(canary));
    }

    #[test]
    fn serialized_values_reject_process_handles() {
        let error = SerializedValue::from_value(&Value::ProcessHandle(7))
            .expect_err("process handles must stay in their supervising runtime");
        assert!(error
            .to_string()
            .contains("Process handles cannot cross task or channel boundaries"));
    }

    #[test]
    fn test_module_init() {
        let module = init();
        assert!(module.contains_key("channel"));
        assert!(module.contains_key("send"));
        assert!(module.contains_key("recv"));
        assert!(module.contains_key("try_recv"));
        assert!(module.contains_key("recv_timeout"));
        assert!(module.contains_key("close"));
        assert!(module.contains_key("select"));
        assert!(module.contains_key("sleep_ms"));
        assert!(module.contains_key("thread_count"));
        // New functions
        assert!(module.contains_key("spawn"));
        assert!(module.contains_key("await_task"));
        assert!(module.contains_key("try_await"));
        assert!(module.contains_key("cancel_task"));
        assert!(module.contains_key("after"));
        assert!(module.contains_key("schedule"));
        assert!(module.contains_key("cancel_schedule"));
    }

    #[test]
    fn a_late_message_is_freed_once_nobody_can_read_it() {
        let runtime = ConcurrencyRuntime::new();
        let open = |id: u64| runtime.channels.lock().unwrap().contains_key(&id);
        let id = |rx: &Value| match rx {
            Value::RxChannelHandle(rx) => rx.0,
            other => panic!("{other:?}"),
        };
        let late = |tx: Value| {
            concurrent_send(&tx, &Value::Int(1)).unwrap();
        };

        // The reader gave up before the message came.
        let (tx, rx) = runtime.create_channel().unwrap();
        let gone = id(&rx);
        drop(rx);
        late(tx);
        // A copy of this one is still held by a task.
        let (tx, rx) = runtime.create_channel().unwrap();
        let kept = id(&rx);
        let in_task = SerializedValue::from_value(&rx).unwrap();
        drop(rx);
        late(tx);
        // Here the sender may still send.
        let (sending, rx) = runtime.create_channel().unwrap();
        let live = id(&rx);
        drop(rx);

        runtime.reap_disconnected_channels();
        assert!(!open(gone));
        assert!(open(kept));
        assert!(open(live));
        drop((in_task, sending));
        runtime.reap_disconnected_channels();
        assert!(!open(kept));
        assert!(!open(live));
    }

    #[test]
    fn test_channel_creation() {
        let pair = concurrent_channel().unwrap();
        // channel() returns [tx, rx]
        assert!(matches!(pair, Value::Array(_)));
        if let Value::Array(ref v) = pair {
            assert_eq!(v.len(), 2);
            assert!(matches!(v[0], Value::TxChannelHandle(_, _)));
            assert!(matches!(v[1], Value::RxChannelHandle(_)));
        }
    }

    #[test]
    fn test_channel_send_recv() {
        let pair = concurrent_channel().unwrap();
        let (tx, rx) = if let Value::Array(ref v) = pair {
            (v[0].clone(), v[1].clone())
        } else {
            panic!("Expected array from channel()");
        };
        let sent = concurrent_send(&tx, &Value::String("hello".to_string())).unwrap();
        assert!(matches!(sent, Value::Bool(true)));
        let received = concurrent_recv(&rx).unwrap();
        assert!(matches!(received, Value::String(s) if s == "hello"));
    }

    #[test]
    fn test_try_recv_empty() {
        let pair = concurrent_channel().unwrap();
        let rx = if let Value::Array(ref v) = pair {
            v[1].clone()
        } else {
            panic!()
        };
        let result = concurrent_try_recv(&rx).unwrap();
        match result {
            Value::EnumValue { variant, .. } => assert_eq!(variant, "None"),
            _ => panic!("Expected Option::None"),
        }
    }

    #[test]
    fn test_channel_close_removes_from_registry() {
        let pair = concurrent_channel().unwrap();
        let (tx, rx) = if let Value::Array(ref v) = pair {
            (v[0].clone(), v[1].clone())
        } else {
            panic!("Expected array from channel()");
        };
        let id = get_handle_id(&rx, "RxChannel").unwrap();

        // Channel should exist
        assert!(RUNTIME.channels.lock().unwrap().contains_key(&id));

        // Close removes receiver from registry
        let closed = concurrent_close(&rx).unwrap();
        assert!(matches!(closed, Value::Bool(true)));

        // Channel should be gone from registry
        assert!(!RUNTIME.channels.lock().unwrap().contains_key(&id));

        // Send on closed channel returns false (crossbeam Disconnected)
        let sent = concurrent_send(&tx, &Value::Int(42)).unwrap();
        assert!(matches!(sent, Value::Bool(false)));

        // Close again returns false (not in registry)
        let closed2 = concurrent_close(&rx).unwrap();
        assert!(matches!(closed2, Value::Bool(false)));
    }

    #[test]
    fn test_serialization_round_trip() {
        let values = vec![
            Value::Int(42),
            Value::Float(12.34),
            Value::Bool(true),
            Value::String("test".to_string()),
            Value::Unit,
        ];

        for val in values {
            let serialized = SerializedValue::from_value(&val).unwrap();
            let deserialized = serialized.to_value();
            match (&val, &deserialized) {
                (Value::Int(a), Value::Int(b)) => assert_eq!(a, b),
                (Value::Float(a), Value::Float(b)) => assert_eq!(a, b),
                (Value::Bool(a), Value::Bool(b)) => assert_eq!(a, b),
                (Value::String(a), Value::String(b)) => assert_eq!(a, b),
                (Value::Unit, Value::Unit) => {}
                _ => panic!("Type mismatch"),
            }
        }
    }

    #[test]
    fn test_serialization_struct() {
        let mut fields = HashMap::new();
        fields.insert("x".to_string(), Value::Int(10));
        fields.insert("y".to_string(), Value::String("hello".to_string()));
        let val = Value::Struct {
            name: "Point".to_string(),
            fields,
        };
        let serialized = SerializedValue::from_value(&val).unwrap();
        let deserialized = serialized.to_value();
        match deserialized {
            Value::Struct { name, fields } => {
                assert_eq!(name, "Point");
                match fields.get("x") {
                    Some(Value::Int(10)) => {}
                    other => panic!("Expected Int(10), got {:?}", other),
                }
                match fields.get("y") {
                    Some(Value::String(s)) if s == "hello" => {}
                    other => panic!("Expected String(\"hello\"), got {:?}", other),
                }
            }
            _ => panic!("Expected Struct"),
        }
    }

    #[test]
    fn test_serialization_enum() {
        let val = Value::EnumValue {
            enum_name: "Color".to_string(),
            variant: "Red".to_string(),
            values: vec![Value::Int(255)],
        };
        let serialized = SerializedValue::from_value(&val).unwrap();
        let deserialized = serialized.to_value();
        match deserialized {
            Value::EnumValue {
                enum_name,
                variant,
                values,
            } => {
                assert_eq!(enum_name, "Color");
                assert_eq!(variant, "Red");
                assert_eq!(values.len(), 1);
                assert!(matches!(&values[0], Value::Int(255)));
            }
            _ => panic!("Expected EnumValue"),
        }
    }

    #[test]
    fn test_thread_count() {
        let count = concurrent_thread_count().unwrap();
        match count {
            Value::Int(n) => assert!(n >= 1),
            _ => panic!("Expected Int"),
        }
    }

    #[test]
    fn test_recv_timeout_negative_clamped() {
        let pair = concurrent_channel().unwrap();
        let rx = if let Value::Array(ref v) = pair {
            v[1].clone()
        } else {
            panic!()
        };
        // Negative timeout should be clamped to 0 and return None immediately
        let result = concurrent_recv_timeout(&rx, -100).unwrap();
        match result {
            Value::EnumValue { variant, .. } => assert_eq!(variant, "None"),
            _ => panic!("Expected None for negative timeout"),
        }
    }

    #[test]
    fn test_parse_interval() {
        assert_eq!(parse_interval("100ms").unwrap(), Duration::from_millis(100));
        assert_eq!(parse_interval("5s").unwrap(), Duration::from_secs(5));
        assert_eq!(parse_interval("2m").unwrap(), Duration::from_secs(120));
        assert_eq!(parse_interval("1h").unwrap(), Duration::from_secs(3600));
        assert_eq!(parse_interval("500").unwrap(), Duration::from_millis(500));
        assert!(parse_interval("abc").is_err());
    }

    #[test]
    fn test_handle_id_extraction() {
        let handle = create_handle_value("Task", 42);
        assert_eq!(get_handle_id(&handle, "Task").unwrap(), 42);
        assert!(get_handle_id(&handle, "RxChannel").is_err());
        assert!(get_handle_id(&handle, "TxChannel").is_err());
        assert!(get_handle_id(&Value::Int(42), "Task").is_err());
    }

    #[test]
    fn test_schedule_rejects_zero_interval() {
        // Int zero
        let handler = Value::Function {
            name: "test".to_string(),
            params: vec![].into(),
            body: crate::ast::Block { statements: vec![] }.into(),
            closure: std::rc::Rc::new(std::cell::RefCell::new(
                crate::interpreter::Environment::new(),
            ))
            .into(),
            contract: None,
            type_params: vec![].into(),
        };
        let result = concurrent_schedule(&Value::Int(0), &handler);
        assert!(result.is_err());

        // Negative
        let result = concurrent_schedule(&Value::Int(-1), &handler);
        assert!(result.is_err());
    }

    #[test]
    fn test_spawn_rejects_parameterized_function() {
        let handler = Value::Function {
            name: "test".to_string(),
            params: vec![crate::ast::Parameter {
                name: "x".to_string(),
                type_annotation: None,
                default: Some(crate::ast::Expression::Integer(42)),
                pattern: None,
            }]
            .into(),
            body: crate::ast::Block { statements: vec![] }.into(),
            closure: std::rc::Rc::new(std::cell::RefCell::new(
                crate::interpreter::Environment::new(),
            ))
            .into(),
            contract: None,
            type_params: vec![].into(),
        };
        let result = concurrent_spawn(&handler);
        assert!(result.is_err());
    }

    #[test]
    fn test_cancel_task_sets_flag_only() {
        // Create a task handle with a known cancel token
        let cancelled = Arc::new(CancelToken::new());
        let task_id = RUNTIME.register_task(Arc::clone(&cancelled)).unwrap();
        let _start = TaskStartGuard::new(&RUNTIME, task_id);
        let handle = create_handle_value("Task", task_id);

        // Cancel should set the flag
        let result = concurrent_cancel_task(&handle).unwrap();
        assert!(matches!(result, Value::Bool(true)));
        assert!(cancelled.is_cancelled());

        // Task state should still be Running (cooperative — not forced)
        let arcs = RUNTIME.get_task_arcs(task_id).unwrap().unwrap();
        assert_eq!(arcs.inner.lock().unwrap().state, TaskState::Running);
    }

    #[test]
    fn test_cancel_schedule_removes_from_registry() {
        let (schedule_id, cancelled, _tick_running) = RUNTIME.register_schedule().unwrap();
        let handle = create_handle_value("Schedule", schedule_id);

        // Should exist
        assert!(RUNTIME.schedules.lock().unwrap().contains_key(&schedule_id));

        // Cancel removes
        let result = concurrent_cancel_schedule(&handle).unwrap();
        assert!(matches!(result, Value::Bool(true)));

        // Flag set
        assert!(cancelled.is_cancelled());

        // Removed from registry
        assert!(!RUNTIME.schedules.lock().unwrap().contains_key(&schedule_id));

        // Second cancel returns false
        let result2 = concurrent_cancel_schedule(&handle).unwrap();
        assert!(matches!(result2, Value::Bool(false)));
    }

    #[test]
    fn test_free_variables_handles_expression_variants() {
        let body = Block {
            statements: vec![
                Statement::Let {
                    name: "bound".to_string(),
                    mutable: false,
                    type_annotation: None,
                    value: Some(Expression::Identifier("seed".to_string())),
                    pattern: None,
                    otherwise: Some(Block {
                        statements: vec![Statement::Return {
                            value: Some(Expression::Binary {
                                left: Box::new(Expression::Identifier("err".to_string())),
                                operator: BinaryOp::Add,
                                right: Box::new(Expression::Identifier("fallback".to_string())),
                            }),
                            otherwise: None,
                        }],
                    }),
                },
                Statement::Expression(Expression::Call {
                    function: Box::new(Expression::Identifier("callee".to_string())),
                    arguments: vec![
                        Expression::MethodCall {
                            object: Box::new(Expression::Identifier("receiver".to_string())),
                            method: "method_lookup".to_string(),
                            arguments: vec![Expression::Identifier("method_arg".to_string())],
                        },
                        Expression::FieldAccess {
                            object: Box::new(Expression::Identifier("record".to_string())),
                            field: "name".to_string(),
                        },
                        Expression::Index {
                            object: Box::new(Expression::Identifier("items".to_string())),
                            index: Box::new(Expression::Identifier("idx".to_string())),
                        },
                        Expression::Array(vec![Expression::Identifier("array_item".to_string())]),
                        Expression::MapLiteral(vec![(
                            Expression::Identifier("map_key".to_string()),
                            Expression::Identifier("map_value".to_string()),
                        )]),
                        Expression::Range {
                            start: Box::new(Expression::Identifier("range_start".to_string())),
                            end: Box::new(Expression::Identifier("range_end".to_string())),
                            inclusive: true,
                        },
                        Expression::InterpolatedString(vec![
                            StringPart::Literal("hello ".to_string()),
                            StringPart::Expr(Expression::Identifier("interpolated".to_string())),
                        ]),
                        Expression::TemplateString(vec![
                            TemplatePart::Expr(Expression::Identifier("template_expr".to_string())),
                            TemplatePart::RawExpr(Expression::Identifier(
                                "template_raw".to_string(),
                            )),
                            TemplatePart::FilteredExpr {
                                expr: Expression::Identifier("template_filtered".to_string()),
                                filters: vec![TemplateFilter {
                                    name: "fmt".to_string(),
                                    args: vec![Expression::Identifier(
                                        "template_filter_arg".to_string(),
                                    )],
                                }],
                            },
                            TemplatePart::RawFilteredExpr {
                                expr: Expression::Identifier("template_raw_filtered".to_string()),
                                filters: vec![TemplateFilter {
                                    name: "raw".to_string(),
                                    args: vec![Expression::Identifier(
                                        "template_raw_filter_arg".to_string(),
                                    )],
                                }],
                            },
                            TemplatePart::ForLoop {
                                var: "item".to_string(),
                                iterable: Expression::Identifier("template_iter".to_string()),
                                body: vec![TemplatePart::Expr(Expression::Binary {
                                    left: Box::new(Expression::Identifier("item".to_string())),
                                    operator: BinaryOp::Add,
                                    right: Box::new(Expression::Binary {
                                        left: Box::new(Expression::Identifier(
                                            "@index".to_string(),
                                        )),
                                        operator: BinaryOp::Add,
                                        right: Box::new(Expression::Identifier(
                                            "template_outer".to_string(),
                                        )),
                                    }),
                                })],
                                empty_body: vec![TemplatePart::Expr(Expression::Identifier(
                                    "template_empty".to_string(),
                                ))],
                            },
                            TemplatePart::IfBlock {
                                condition: Expression::Identifier("template_if".to_string()),
                                then_parts: vec![TemplatePart::Expr(Expression::Identifier(
                                    "template_then".to_string(),
                                ))],
                                elif_chains: vec![(
                                    Expression::Identifier("template_elif".to_string()),
                                    vec![TemplatePart::Expr(Expression::Identifier(
                                        "template_elif_body".to_string(),
                                    ))],
                                )],
                                else_parts: vec![TemplatePart::Expr(Expression::Identifier(
                                    "template_else".to_string(),
                                ))],
                            },
                            TemplatePart::Partial {
                                name: "card".to_string(),
                                data_expr: Some(Expression::Identifier(
                                    "template_partial".to_string(),
                                )),
                            },
                        ]),
                        Expression::StructLiteral {
                            name: "Point".to_string(),
                            fields: vec![(
                                "x".to_string(),
                                Expression::Identifier("struct_value".to_string()),
                            )],
                        },
                        Expression::EnumVariant {
                            enum_name: "Result".to_string(),
                            variant: "Ok".to_string(),
                            arguments: vec![Expression::Identifier("enum_arg".to_string())],
                        },
                        Expression::Lambda {
                            params: vec![
                                Parameter {
                                    name: "first".to_string(),
                                    type_annotation: None,
                                    default: Some(Expression::Identifier(
                                        "lambda_default".to_string(),
                                    )),
                                    pattern: None,
                                },
                                Parameter {
                                    name: "_tuple".to_string(),
                                    type_annotation: None,
                                    default: Some(Expression::Identifier(
                                        "lambda_pattern_default".to_string(),
                                    )),
                                    pattern: Some(Pattern::Tuple(vec![
                                        Pattern::Variable("left".to_string()),
                                        Pattern::Variable("right".to_string()),
                                    ])),
                                },
                            ],
                            body: Block {
                                statements: vec![Statement::Expression(Expression::Binary {
                                    left: Box::new(Expression::Identifier("first".to_string())),
                                    operator: BinaryOp::Add,
                                    right: Box::new(Expression::Binary {
                                        left: Box::new(Expression::Identifier("right".to_string())),
                                        operator: BinaryOp::Add,
                                        right: Box::new(Expression::Identifier(
                                            "lambda_free".to_string(),
                                        )),
                                    }),
                                })],
                            },
                        },
                        Expression::Block(Block {
                            statements: vec![
                                Statement::Let {
                                    name: "block_local".to_string(),
                                    mutable: false,
                                    type_annotation: None,
                                    value: Some(Expression::Identifier("block_init".to_string())),
                                    pattern: None,
                                    otherwise: None,
                                },
                                Statement::Expression(Expression::Identifier(
                                    "block_free".to_string(),
                                )),
                            ],
                        }),
                        Expression::IfExpr {
                            condition: Box::new(Expression::Identifier("if_cond".to_string())),
                            then_branch: Box::new(Expression::Identifier("if_then".to_string())),
                            else_branch: Box::new(Expression::Identifier("if_else".to_string())),
                        },
                        Expression::Match {
                            scrutinee: Box::new(Expression::Identifier("match_input".to_string())),
                            arms: vec![MatchArm {
                                pattern: Pattern::Tuple(vec![
                                    Pattern::Variable("match_left".to_string()),
                                    Pattern::Variable("match_right".to_string()),
                                ]),
                                guard: Some(Expression::Identifier("match_guard".to_string())),
                                body: Expression::Binary {
                                    left: Box::new(Expression::Identifier(
                                        "match_left".to_string(),
                                    )),
                                    operator: BinaryOp::Add,
                                    right: Box::new(Expression::Identifier(
                                        "match_body_free".to_string(),
                                    )),
                                },
                            }],
                        },
                        Expression::Assign {
                            target: Box::new(Expression::Identifier("assign_target".to_string())),
                            value: Box::new(Expression::Identifier("assign_value".to_string())),
                        },
                        Expression::Await(Box::new(Expression::Identifier("awaited".to_string()))),
                        Expression::Try(Box::new(Expression::Identifier("tried".to_string()))),
                        Expression::TryCatch {
                            body: Block {
                                statements: vec![Statement::Expression(Expression::Identifier(
                                    "catch_free".to_string(),
                                ))],
                            },
                        },
                    ],
                }),
            ],
        };

        let free = free_variables(&body);
        let expected = ids(&[
            "array_item",
            "assign_target",
            "assign_value",
            "awaited",
            "block_free",
            "block_init",
            "callee",
            "catch_free",
            "enum_arg",
            "fallback",
            "if_cond",
            "if_else",
            "if_then",
            "idx",
            "interpolated",
            "items",
            "lambda_default",
            "lambda_free",
            "lambda_pattern_default",
            "map_key",
            "map_value",
            "match_body_free",
            "match_guard",
            "match_input",
            "method_arg",
            "method_lookup",
            "range_end",
            "range_start",
            "receiver",
            "record",
            "seed",
            "struct_value",
            "template_elif",
            "template_elif_body",
            "template_else",
            "template_empty",
            "template_expr",
            "template_filter_arg",
            "template_filtered",
            "template_if",
            "template_iter",
            "template_outer",
            "template_partial",
            "template_raw",
            "template_raw_filter_arg",
            "template_raw_filtered",
            "template_then",
            "tried",
        ]);

        assert_eq!(free, expected);
        assert!(!free.contains("bound"));
        assert!(!free.contains("err"));
        assert!(!free.contains("item"));
        assert!(!free.contains("@index"));
        assert!(!free.contains("first"));
        assert!(!free.contains("right"));
        assert!(!free.contains("match_left"));
        assert!(!free.contains("Point"));
        assert!(!free.contains("Result"));
    }

    #[test]
    fn test_free_variables_nested_closures_do_not_leak_inner_bindings() {
        let body = Block {
            statements: vec![
                Statement::Expression(Expression::Lambda {
                    params: vec![],
                    body: Block {
                        statements: vec![Statement::Let {
                            name: "inner_only".to_string(),
                            mutable: false,
                            type_annotation: None,
                            value: Some(Expression::Identifier("captured".to_string())),
                            pattern: None,
                            otherwise: None,
                        }],
                    },
                }),
                Statement::Expression(Expression::Identifier("inner_only".to_string())),
            ],
        };

        assert_eq!(free_variables(&body), ids(&["captured", "inner_only"]));
    }

    #[test]
    fn test_free_variables_destructuring_patterns_bind_names() {
        let body = Block {
            statements: vec![
                Statement::Let {
                    name: "_tuple".to_string(),
                    mutable: false,
                    type_annotation: None,
                    value: Some(Expression::Identifier("source".to_string())),
                    pattern: Some(Pattern::Tuple(vec![
                        Pattern::Variable("left".to_string()),
                        Pattern::Map {
                            fields: vec![(
                                "name".to_string(),
                                Pattern::Variable("right".to_string()),
                            )],
                            rest: Some("rest".to_string()),
                        },
                    ])),
                    otherwise: None,
                },
                Statement::Expression(Expression::Binary {
                    left: Box::new(Expression::Identifier("left".to_string())),
                    operator: BinaryOp::Add,
                    right: Box::new(Expression::Binary {
                        left: Box::new(Expression::Identifier("right".to_string())),
                        operator: BinaryOp::Add,
                        right: Box::new(Expression::Identifier("rest".to_string())),
                    }),
                }),
            ],
        };

        assert_eq!(free_variables(&body), ids(&["source"]));
    }

    #[test]
    fn test_free_variables_match_arm_bindings_scoped_correctly() {
        let body = Block {
            statements: vec![
                Statement::Expression(Expression::Match {
                    scrutinee: Box::new(Expression::Identifier("input".to_string())),
                    arms: vec![
                        MatchArm {
                            pattern: Pattern::Variable("value".to_string()),
                            guard: Some(Expression::Binary {
                                left: Box::new(Expression::Identifier("value".to_string())),
                                operator: BinaryOp::Add,
                                right: Box::new(Expression::Identifier("guard_free".to_string())),
                            }),
                            body: Expression::Binary {
                                left: Box::new(Expression::Identifier("value".to_string())),
                                operator: BinaryOp::Add,
                                right: Box::new(Expression::Identifier("body_free".to_string())),
                            },
                        },
                        MatchArm {
                            pattern: Pattern::Wildcard,
                            guard: None,
                            body: Expression::Identifier("fallback".to_string()),
                        },
                    ],
                }),
                Statement::Expression(Expression::Identifier("value".to_string())),
            ],
        };

        assert_eq!(
            free_variables(&body),
            ids(&["body_free", "fallback", "guard_free", "input", "value"])
        );
    }

    #[test]
    fn helper_dependencies_reject_secrets_and_handles_with_path() {
        let canary = "task-helper-secret-canary";
        let root = Rc::new(RefCell::new(crate::interpreter::Environment::new()));
        root.borrow_mut().define(
            "TOKEN".to_string(),
            Value::Secret(
                crate::interpreter::SecretValue::new("TASK_SECRET", canary).expect("valid secret"),
            ),
        );
        root.borrow_mut()
            .define("PROC".to_string(), Value::ProcessHandle(9));
        let helper = |name: &str, uses: &str| Value::Function {
            name: name.to_string(),
            params: vec![].into(),
            body: Block {
                statements: vec![Statement::Expression(Expression::Identifier(
                    uses.to_string(),
                ))],
            }
            .into(),
            closure: Rc::clone(&root).into(),
            contract: None,
            type_params: vec![].into(),
        };
        root.borrow_mut()
            .define("leaf".to_string(), helper("leaf", "TOKEN"));
        root.borrow_mut()
            .define("mid".to_string(), helper("mid", "leaf"));
        root.borrow_mut()
            .define("proc_user".to_string(), helper("proc_user", "PROC"));

        for (entry, path) in [
            ("mid", "task -> mid -> leaf -> TOKEN"),
            ("proc_user", "task -> proc_user -> PROC"),
        ] {
            let handler = Value::Function {
                name: "handler".to_string(),
                params: vec![].into(),
                body: Block {
                    statements: vec![Statement::Expression(Expression::Call {
                        function: Box::new(Expression::Identifier(entry.to_string())),
                        arguments: vec![],
                    })],
                }
                .into(),
                closure: Rc::clone(&root).into(),
                contract: None,
                type_params: vec![].into(),
            };
            let err = match validate_and_capture("spawn", &handler) {
                Err(e) => e.to_string(),
                Ok(_) => panic!("{entry}: capture should fail"),
            };
            assert!(err.contains(path), "{entry}: {err}");
            assert!(!err.contains(canary), "secret leaked: {err}");
        }
    }

    #[test]
    fn panicking_task_releases_captured_channel_sender() {
        let (sender, receiver) = crossbeam::unbounded::<SerializedValue>();
        let root = Rc::new(RefCell::new(crate::interpreter::Environment::new()));
        root.borrow_mut().define(
            "tx".to_string(),
            Value::TxChannelHandle(0, crate::interpreter::ChannelSender(Arc::new(sender))),
        );
        let panic_binding = "boom".to_string();
        root.borrow_mut().define(
            panic_binding,
            Value::NativeFunction {
                name: "trigger_panic".to_string(),
                arity: 0,
                max_arity: 0,
                requires: None,
                func: |_| panic!("captured-sender regression panic"),
            },
        );
        let source = "fn helper() { tx\n boom() }\nlet handler = fn() { helper() }";
        let program = crate::parser::Parser::new(crate::lexer::Lexer::new(source).collect())
            .parse()
            .unwrap();
        let mut interpreter = crate::interpreter::Interpreter::new();
        interpreter.restore_env(Rc::clone(&root));
        interpreter.eval(&program).unwrap();
        let handler = root.borrow().get("handler").unwrap();
        let (capture, body) = validate_and_capture("spawn", &handler).unwrap();
        drop(handler);
        root.borrow_mut().tear_down(); // release the caller's sender and closure cycles
        drop(interpreter);
        drop(root);
        let panic = catch_unwind(AssertUnwindSafe(|| {
            run_in_fresh_interpreter(&capture, &body)
        }))
        .expect_err("native panic must propagate to the task catch boundary");
        assert_eq!(
            panic.downcast_ref::<&str>(),
            Some(&"captured-sender regression panic")
        );
        drop(capture); // release the durable capture's sender
        assert!(
            matches!(
                receiver.try_recv(),
                Err(crossbeam::TryRecvError::Disconnected)
            ),
            "a panicking task retained a sender in its copied scope cycle"
        );
    }

    #[test]
    fn task_scopes_are_freed_after_helpers_run() {
        // Rebuilt helpers close over the scope that holds them (a cycle).
        // Without the teardown each task would leak its scopes.
        let root = Rc::new(RefCell::new(crate::interpreter::Environment::new()));
        root.borrow_mut().define("BASE".to_string(), Value::Int(1));
        root.borrow_mut().define(
            "inc".to_string(),
            Value::Function {
                name: "inc".to_string(),
                params: vec![].into(),
                body: Block {
                    statements: vec![Statement::Expression(Expression::Identifier(
                        "BASE".to_string(),
                    ))],
                }
                .into(),
                closure: Rc::clone(&root).into(),
                contract: None,
                type_params: vec![].into(),
            },
        );
        let handler = Value::Function {
            name: "handler".to_string(),
            params: vec![].into(),
            body: Block {
                statements: vec![Statement::Expression(Expression::Call {
                    function: Box::new(Expression::Identifier("inc".to_string())),
                    arguments: vec![],
                })],
            }
            .into(),
            closure: Rc::clone(&root).into(),
            contract: None,
            type_params: vec![].into(),
        };
        let (capture, body) = validate_and_capture("spawn", &handler).expect("capture");
        let (result, scopes) = run_task_body(&capture, &body, None);
        assert!(matches!(result, Ok(Value::Int(1))), "{result:?}");
        assert!(!scopes.is_empty());
        assert!(
            scopes.iter().all(|w| w.upgrade().is_none()),
            "task scopes still alive after the task finished"
        );
    }

    #[test]
    fn struct_invariants_do_not_outlive_the_calling_interpreter() {
        // Interpreter A registers an invariant; interpreter B on the same
        // thread has none. B's task must not apply A's rule.
        let run = |src: &str| {
            let mut interp = crate::interpreter::Interpreter::new();
            let program = crate::parser::Parser::new(crate::lexer::Lexer::new(src).collect())
                .parse()
                .unwrap();
            interp.eval(&program)
        };
        run("struct Counter { value: Int }\nimpl Counter { invariant value >= 0 }").unwrap();
        let result = run(
            "import { spawn, await_task } from \"std/concurrent\"\nstruct Counter { value: Int }\nlet r = await_task(spawn(fn() { Counter { value: -1 } }))\nstr(r)",
        )
        .unwrap();
        assert!(
            matches!(result, Value::String(ref s) if s.contains("value: -1")),
            "{result:?}"
        );
        TASK_CONTEXT.with(|cell| {
            assert!(cell.borrow().invariants.is_empty());
            assert!(cell.borrow().script.is_none());
        });
    }

    #[test]
    fn enum_constructor_capture_preserves_alias_and_arity() {
        let root = Rc::new(RefCell::new(crate::interpreter::Environment::new()));
        root.borrow_mut().define(
            "alias".to_string(),
            Value::EnumConstructor {
                enum_name: "Message".to_string(),
                variant: "Item".to_string(),
                arity: 1,
            },
        );
        let handler = Value::Function {
            name: "handler".to_string(),
            params: vec![].into(),
            body: Block {
                statements: vec![Statement::Expression(Expression::Call {
                    function: Box::new(Expression::Identifier("alias".to_string())),
                    arguments: vec![Expression::Integer(42)],
                })],
            }
            .into(),
            closure: Rc::clone(&root).into(),
            contract: None,
            type_params: vec![].into(),
        };
        let (capture, body) = validate_and_capture("spawn", &handler)
            .unwrap_or_else(|e| panic!("constructor is plain metadata: {e}"));
        let result = run_in_fresh_interpreter(&capture, &body).unwrap();
        assert!(
            matches!(result, Value::EnumValue { ref enum_name, ref variant, ref values }
            if enum_name == "Message" && variant == "Item"
                && matches!(values.as_slice(), [Value::Int(42)]))
        );
        let mut interp = crate::interpreter::Interpreter::new();
        let envs = rebuild_scopes(&mut interp, &capture);
        assert!(matches!(
            envs[capture.body_scope].borrow().get("alias"),
            Some(Value::EnumConstructor { arity: 1, .. })
        ));
        for env in &envs {
            env.borrow_mut().tear_down();
        }
    }

    #[test]
    fn helper_chain_diagnostic_storage_is_linear() {
        const LENGTH: usize = 256;
        let root = Rc::new(RefCell::new(crate::interpreter::Environment::new()));
        for index in 0..LENGTH {
            let next = if index + 1 < LENGTH {
                Expression::Identifier(format!("helper{}", index + 1))
            } else {
                Expression::Integer(42)
            };
            root.borrow_mut().define(
                format!("helper{index}"),
                Value::Function {
                    name: format!("helper{index}"),
                    params: vec![].into(),
                    body: Block {
                        statements: vec![Statement::Expression(next)],
                    }
                    .into(),
                    closure: Rc::clone(&root).into(),
                    contract: None,
                    type_params: vec![].into(),
                },
            );
        }
        let mut builder = CaptureBuilder::default();
        builder.capture_names(
            &root,
            &HashSet::from(["helper0".to_string()]),
            &["task".to_string()],
        );
        root.borrow_mut().tear_down();
        assert!(builder.failures.is_empty());
        assert_eq!(
            builder
                .scopes
                .iter()
                .map(|s| s.functions.len())
                .sum::<usize>(),
            LENGTH
        );
        assert_eq!(
            builder.paths.len(),
            LENGTH + 1,
            "diagnostics should copy each name once, not every path prefix"
        );
        let expected_path = std::iter::once("task".to_string())
            .chain((0..LENGTH).map(|i| format!("helper{i}")))
            .collect::<Vec<_>>()
            .join(" -> ");
        assert_eq!(builder.format_path(LENGTH), expected_path);
    }

    #[test]
    fn helper_closure_cycle_is_captured_once() {
        // A helper that refers to itself through its own closure scope must
        // not loop while capturing.
        let root = Rc::new(RefCell::new(crate::interpreter::Environment::new()));
        let rec = Value::Function {
            name: "rec".to_string(),
            params: vec![].into(),
            body: Block {
                statements: vec![Statement::Expression(Expression::Call {
                    function: Box::new(Expression::Identifier("rec".to_string())),
                    arguments: vec![],
                })],
            }
            .into(),
            closure: Rc::clone(&root).into(),
            contract: None,
            type_params: vec![].into(),
        };
        root.borrow_mut().define("rec".to_string(), rec.clone());
        let handler = Value::Function {
            name: "handler".to_string(),
            params: vec![].into(),
            body: Block {
                statements: vec![Statement::Expression(Expression::Identifier(
                    "rec".to_string(),
                ))],
            }
            .into(),
            closure: Rc::clone(&root).into(),
            contract: None,
            type_params: vec![].into(),
        };
        let (captured, _) = validate_and_capture("spawn", &handler).expect("capture");
        let functions: usize = captured.scopes.iter().map(|s| s.functions.len()).sum();
        assert_eq!(functions, 1);
    }

    #[test]
    fn test_validate_and_capture_filters_unused_user_functions() {
        let mut env = crate::interpreter::Environment::new();
        env.define("used_data".to_string(), Value::Int(7));
        env.define("unused_data".to_string(), Value::Int(99));
        env.define(
            "unused_user_fn".to_string(),
            no_param_function(Block {
                statements: vec![Statement::Expression(Expression::Integer(1))],
            }),
        );

        let handler = Value::Function {
            name: "handler".to_string(),
            params: vec![].into(),
            body: Block {
                statements: vec![Statement::Expression(Expression::Identifier(
                    "used_data".to_string(),
                ))],
            }
            .into(),
            closure: Rc::new(RefCell::new(env)).into(),
            contract: None,
            type_params: vec![].into(),
        };

        let (captured, _) = validate_and_capture("spawn", &handler).expect("capture should work");
        let scope = &captured.scopes[captured.body_scope];
        assert!(scope.bindings.values.contains_key("used_data"));
        assert!(!scope.bindings.values.contains_key("unused_data"));
        assert!(scope.functions.is_empty());
        assert!(scope.bindings.native_fns.is_empty());
    }
}
