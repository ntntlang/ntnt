//! Worker-local lease supervision. No jobs or task-history entries are spawned.
use super::*;
use std::sync::{Condvar, Weak};
use std::time::{Duration, Instant};

mod fallback;

// The invoking stack is the sole owner. Its disappearance also wakes an
// optional helper in network I/O, independently of the keeper loop.
type Window = tokio::sync::watch::Sender<()>;

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Policy {
    pub duration_ms: i64,
}
impl Default for Policy {
    fn default() -> Self {
        Self {
            duration_ms: 300_000,
        }
    }
}
impl Policy {
    pub fn parse(value: Option<&Value>) -> Result<Self> {
        match value {
            None => Ok(Self::default()),
            Some(Value::Int(seconds)) if (10..=86400).contains(seconds) => Ok(Self {
                duration_ms: seconds * 1000,
            }),
            _ => Err(IntentError::type_error(
                "lease_seconds must be an integer from 10 through 86400",
            )),
        }
    }
    fn renewal_interval(self) -> Duration {
        Duration::from_millis((self.duration_ms / 3).clamp(1, 30_000) as u64)
    }
}

/// Delay before retrying a renewal that hit transient store contention.
const CONTENTION_RETRY: Duration = Duration::from_millis(25);

#[derive(Clone)]
struct Assignment {
    id: String,
    token: String,
    cancel: Arc<CancelToken>,
    policy: Policy,
    window: Weak<Window>,
}
#[derive(Default)]
struct State {
    stopped: bool,
    assignment: Option<Assignment>,
    #[cfg(test)]
    manual: Option<ManualClock>,
}

#[cfg(test)]
struct ManualClock {
    now: Instant,
    reply: Option<std::sync::mpsc::Sender<Tick>>,
}

#[cfg(test)]
#[derive(Debug)]
pub(super) enum Tick {
    Waiting(Instant),
    Attempt { next: Instant, result: Result<bool> },
    Cancelled,
}

pub(super) struct Keeper {
    shared: Arc<(Mutex<State>, Condvar)>,
    shared_redis: bool,
}
impl Keeper {
    pub fn new(info: KvHandleInfo) -> Result<Self> {
        Self::start(info, false)
    }

    pub fn shared_redis(info: KvHandleInfo) -> Result<Self> {
        Self::start(info, true)
    }

    fn start(info: KvHandleInfo, shared_redis: bool) -> Result<Self> {
        let shared = Arc::new((Mutex::new(State::default()), Condvar::new()));
        let state = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("ntnt-job-lease".into())
            .spawn(move || {
                let handle = info.to_value();
                let mut fallback = shared_redis.then(fallback::Fallback::default);
                let mut previous = String::new();
                let mut next = Instant::now();
                loop {
                    let (lock, wake) = &*state;
                    let mut current = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if current.stopped {
                        break;
                    }
                    if let Some(lane) = fallback.as_mut().filter(|lane| lane.expired()) {
                        drop(current);
                        lane.clear();
                        continue;
                    }
                    let Some(assignment) = current.assignment.clone() else {
                        drop(wake.wait(current).unwrap_or_else(|e| e.into_inner()));
                        continue;
                    };
                    // In tests a tick runs one pass of this same loop. Hold time
                    // still between acknowledgements, including on spurious wakes.
                    #[cfg(test)]
                    let tick = if let Some(clock) = &mut current.manual {
                        let Some(reply) = clock.reply.take() else {
                            drop(wake.wait(current).unwrap());
                            continue;
                        };
                        Some((clock.now, reply))
                    } else {
                        None
                    };
                    let now = || {
                        #[cfg(test)]
                        if let Some((now, _)) = &tick {
                            return *now;
                        }
                        Instant::now()
                    };
                    if assignment.token != previous {
                        previous = assignment.token.clone();
                        if let Some(lane) = &mut fallback {
                            lane.next_assignment();
                        }
                        next = now() + assignment.policy.renewal_interval();
                    }
                    let remaining = next.saturating_duration_since(now());
                    if !remaining.is_zero() {
                        #[cfg(test)]
                        if let Some((_, reply)) = tick {
                            let _ = reply.send(Tick::Waiting(next));
                            continue;
                        }
                        drop(
                            wake.wait_timeout(current, remaining)
                                .unwrap_or_else(|e| e.into_inner()),
                        );
                        continue;
                    }
                    if assignment.cancel.is_cancelled() {
                        current.assignment = None;
                        drop(current);
                        if let Some(lane) = &mut fallback {
                            lane.clear();
                        }
                        #[cfg(test)]
                        if let Some((_, reply)) = tick {
                            let _ = reply.send(Tick::Cancelled);
                        }
                        continue;
                    }
                    drop(current);
                    let started = now();
                    let mut sent = started;
                    let mut renew = || {
                        if let Some(lane) = &mut fallback {
                            return lane.renew(&handle, &info.endpoint.url, &assignment, &mut sent);
                        }
                        kv::job_leases::renew(
                            &handle,
                            &assignment.id,
                            &assignment.token,
                            assignment.policy.duration_ms,
                        )
                    };
                    #[cfg(test)]
                    let result = if tick.is_some() {
                        if shared_redis {
                            kv::conditional::timing::gated_io(renew)
                        } else {
                            super::lease_tests::retry_local_busy("renew", renew)
                        }
                    } else {
                        renew()
                    };
                    #[cfg(not(test))]
                    let result = renew();
                    let retry_after = match &result {
                        Ok(true) => {
                            assignment.cancel.renew_deadline(
                                sent + Duration::from_millis(assignment.policy.duration_ms as u64),
                            );
                            assignment.policy.renewal_interval()
                        }
                        Ok(false) => {
                            assignment.cancel.cancel();
                            assignment.policy.renewal_interval()
                        }
                        // Contention is momentary: retry soon instead of losing a
                        // whole renewal interval (three misses expire the lease).
                        Err(error)
                            if kv::conditional::is_contention_error(error)
                                || fallback.as_ref().is_some_and(fallback::Fallback::pending) =>
                        {
                            CONTENTION_RETRY
                        }
                        // Other failures: the independent monotonic deadline
                        // still expires the attempt.
                        Err(_) => assignment.policy.renewal_interval(),
                    };
                    if let Some(lane) = fallback
                        .as_mut()
                        .filter(|_| assignment.cancel.is_cancelled())
                    {
                        lane.clear();
                    }
                    // A private reply can arrive several ticks after dispatch.
                    // Charge that time to both the deadline and next renewal.
                    let anchor = if sent != started && matches!(result, Ok(true)) {
                        sent
                    } else {
                        now()
                    };
                    next = anchor + retry_after;
                    #[cfg(test)]
                    if let Some((_, reply)) = tick {
                        let _ = reply.send(Tick::Attempt { next, result });
                    }
                }
            })
            .map_err(|e| {
                IntentError::runtime_error(format!("cannot start job lease supervisor: {e}"))
            })?;
        Ok(Self {
            shared,
            shared_redis,
        })
    }

    #[cfg(test)]
    pub(super) fn controlled(info: KvHandleInfo, now: Instant) -> Self {
        let keeper = Self::new(info).unwrap();
        keeper.freeze(now);
        keeper
    }

    #[cfg(test)]
    pub(super) fn freeze(&self, now: Instant) {
        self.shared.0.lock().unwrap().manual = Some(ManualClock { now, reply: None });
    }

    #[cfg(test)]
    pub(super) fn tick(&self, at: Instant) -> Tick {
        const HANG_GUARD: Duration = Duration::from_secs(60);
        let (send, receive) = std::sync::mpsc::channel();
        let (lock, wake) = &*self.shared;
        let mut state = lock.lock().unwrap();
        let clock = state.manual.as_mut().unwrap();
        assert!(at >= clock.now && clock.reply.is_none());
        clock.now = at;
        clock.reply = Some(send);
        state
            .assignment
            .as_ref()
            .expect("no attached lease")
            .cancel
            .set_test_now(at);
        drop(state);
        wake.notify_one();
        receive
            .recv_timeout(HANG_GUARD)
            .expect("keeper did not acknowledge tick")
    }

    pub fn attach(&self, claim: &kv::job_leases::Claim, sent: Instant, policy: Policy) -> Scope {
        let previous = CURRENT_CANCEL_TOKEN.with(|c| c.borrow().clone());
        // Starting the deadline at send-time is conservative about RPC latency.
        let remaining = claim
            .deadline_ms
            .saturating_sub(claim.observed_now_ms)
            .max(0) as u64;
        let cancel = Arc::new(CancelToken::with_parent_deadline(
            previous.clone(),
            sent + Duration::from_millis(remaining),
        ));
        // Freeze both local clocks before publishing the assignment. The
        // stale worker must lose at the store, not through local cancellation.
        #[cfg(test)]
        if super::claim_tests::AFTER_CLAIM.get().is_some() || super::persistence_tests::controlled()
        {
            self.freeze(sent);
            cancel.set_test_now(sent);
        }
        CURRENT_CANCEL_TOKEN.with(|c| *c.borrow_mut() = Some(Arc::clone(&cancel)));
        let (lock, wake) = &*self.shared;
        lock.lock().unwrap_or_else(|e| e.into_inner()).assignment = Some(Assignment {
            id: claim.id.clone(),
            token: claim.token.clone(),
            cancel: Arc::clone(&cancel),
            policy,
            window: Weak::new(),
        });
        wake.notify_all();
        Scope {
            shared: Arc::clone(&self.shared),
            token: claim.token.clone(),
            cancel,
            previous,
            attached: true,
            shared_redis: self.shared_redis,
        }
    }
}
impl Drop for Keeper {
    fn drop(&mut self) {
        let (lock, wake) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state.stopped = true;
        if let Some(a) = state.assignment.take() {
            a.cancel.cancel();
        }
        wake.notify_all();
        // No join on a potentially stalled filesystem operation during shutdown.
        // The one supervisor exits after its in-flight renewal returns.
    }
}

pub(super) struct Scope {
    shared: Arc<(Mutex<State>, Condvar)>,
    token: String,
    pub cancel: Arc<CancelToken>,
    previous: Option<Arc<CancelToken>>,
    attached: bool,
    shared_redis: bool,
}

// `executing` also covers activation and rate limiting. A stalled pre-body
// operation must not acquire an independent source of indefinite renewals.
struct Invocation<'a> {
    scope: &'a Scope,
    // Only the invoking stack owns the strong reference. An old connector
    // cannot keep a window alive through unwind, detach or a new assignment.
    window: Option<Arc<Window>>,
}
impl Drop for Invocation<'_> {
    fn drop(&mut self) {
        let (lock, wake) = &*self.scope.shared;
        // Synchronize with the condition wait, but never inspect poisoned
        // state or panic a second time during unwinding.
        let _state = lock.lock();
        self.window.take();
        wake.notify_one();
    }
}
impl Scope {
    // A shared fallback may have waited for the keeper. Check cancellation
    // after that wait, and never hold its lock while running application code.
    pub fn invoke<T>(&self, f: impl FnOnce() -> T) -> Option<T> {
        let _guard = if self.shared_redis {
            let window = Arc::new(Window::new(()));
            let mut state = self
                .shared
                .0
                .lock()
                .expect("lease state poisoned before user invocation");
            let assignment = state
                .assignment
                .as_mut()
                .filter(|a| a.token == self.token)?;
            assignment.window = Arc::downgrade(&window);
            Some(Invocation {
                scope: self,
                window: Some(window),
            })
        } else {
            None
        };
        (!self.cancel.is_cancelled()).then(f)
    }

    pub fn detach(&mut self) {
        if !self.attached {
            return;
        }
        self.attached = false;
        self.cancel.cancel();
        CURRENT_CANCEL_TOKEN.with(|c| *c.borrow_mut() = self.previous.take());
        let (lock, wake) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        if state
            .assignment
            .as_ref()
            .is_some_and(|a| a.token == self.token)
        {
            state.assignment = None;
        }
        wake.notify_all();
    }
}

pub(super) fn ready_data(data: &HashMap<String, Value>) -> HashMap<String, Value> {
    let mut ready = data.clone();
    let status = match data.get("_lease_ready_status") {
        Some(Value::String(s)) if matches!(s.as_str(), "pending" | "scheduled" | "retrying") => {
            s.clone()
        }
        // Queued legacy "failed" records are runnable retries, not terminal history.
        _ => "pending".into(),
    };
    ready.insert("status".into(), Value::String(status));
    for name in [
        "claim_token",
        "worker_id",
        "execution_phase",
        "lease_expires_at_ms",
        "_lease_ready_status",
    ] {
        ready.remove(name);
    }
    ready
}

impl Drop for Scope {
    fn drop(&mut self) {
        self.detach();
    }
}

/// Read-only lease projection; legacy active work is never silently replayed.
pub(super) fn inspect(handle: &Value, data: &mut HashMap<String, Value>) -> Result<()> {
    inspect_snapshot(handle, data, true)
}
fn inspect_snapshot(
    handle: &Value,
    data: &mut HashMap<String, Value>,
    refresh: bool,
) -> Result<()> {
    let inflight = matches!(data.get("status"),Some(Value::String(s)) if matches!(s.as_str(),"active"|"claimed"));
    if !inflight {
        return Ok(());
    }
    let Some(Value::String(id)) = data.get("id") else {
        return Ok(());
    };
    let id = id.clone();
    if let Some(lease) = kv::job_leases::get(handle, &id)? {
        if !matches!(data.get("claim_token"),Some(Value::String(token)) if token==&lease.token) {
            if refresh {
                if let Value::Map(fresh) = kv::kv_get(handle, &format!("jobs:data:{id}"))? {
                    *data = fresh;
                    return inspect_snapshot(handle, data, false);
                }
            }
            return Err(IntentError::runtime_error(
                "job ownership changed during inspection; retry",
            ));
        }
        data.insert("worker_id".into(), Value::String(lease.owner));
        data.insert("claim_token".into(), Value::String(lease.token));
        data.insert("execution_phase".into(), Value::String(lease.phase));
        data.insert("lease_expires_at_ms".into(), Value::Int(lease.deadline_ms));
    } else {
        // Completion could have raced the first read. Prefer its newer state.
        if refresh {
            if let Value::Map(fresh) = kv::kv_get(handle, &format!("jobs:data:{id}"))? {
                *data = fresh;
                return inspect_snapshot(handle, data, false);
            }
            return Err(IntentError::runtime_error(
                "job disappeared during inspection",
            ));
        }
        if matches!(data.get("status"),Some(Value::String(s)) if matches!(s.as_str(),"active"|"claimed"))
        {
            let reason = if data.contains_key("claim_token") {
                "missing_lease"
            } else {
                "legacy_active_without_lease"
            };
            data.insert("status".into(), Value::String("outcome_unknown".into()));
            data.insert("recovery_reason".into(), Value::String(reason.into()));
        }
    }
    Ok(())
}
