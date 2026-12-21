//! Secondary job interpreters evaluate application setup, but do not own
//! the process's queue. Keep this role narrower than ExecutionMode::Worker:
//! the CLI's first pass also uses Worker mode and must publish configuration.
use super::*;
use std::sync::MutexGuard;

#[derive(Clone, PartialEq)]
pub(super) struct Setup {
    pub(super) store: KvHandleInfo,
    pub(super) lease: leases::Policy,
    retention: HistoryRetention,
    pub(super) source: Option<String>,
    testing: bool,
}

// configure_queue installs the persistent settings under kv_handle_info.
// Testing capture and the entry file have independent writers. Never carry
// these guards into application code or wait for them under the pool locks.
struct Selection {
    store: MutexGuard<'static, Option<KvHandleInfo>>,
    source: MutexGuard<'static, Option<String>>,
    test: MutexGuard<'static, Option<TestQueue>>,
}

impl Selection {
    fn current_store() -> Result<MutexGuard<'static, Option<KvHandleInfo>>> {
        JOB_RUNTIME
            .kv_handle_info
            .lock()
            .map_err(|_| IntentError::runtime_error("job store lock poisoned"))
    }

    fn lock(
        mut store: MutexGuard<'static, Option<KvHandleInfo>>,
        initialize: bool,
    ) -> Result<Self> {
        if initialize && store.is_none() {
            JOB_RUNTIME.init_locked(&mut store)?;
        }
        let source = JOB_RUNTIME
            .source_file
            .lock()
            .map_err(|_| IntentError::runtime_error("job source lock poisoned"))?;
        let test = JOB_RUNTIME
            .test_queue
            .lock()
            .map_err(|_| IntentError::runtime_error("job testing lock poisoned"))?;
        Ok(Self {
            store,
            source,
            test,
        })
    }

    fn snapshot(&self) -> Result<Setup> {
        Ok(Setup {
            store: self
                .store
                .clone()
                .ok_or_else(|| IntentError::runtime_error("job store unavailable"))?,
            lease: *JOB_RUNTIME
                .lease_policy
                .read()
                .map_err(|_| IntentError::runtime_error("job lease policy lock poisoned"))?,
            retention: *JOB_RUNTIME
                .history_retention
                .read()
                .map_err(|_| IntentError::runtime_error("job retention lock poisoned"))?,
            source: self.source.clone(),
            testing: self.test.is_some(),
        })
    }
}

impl Setup {
    pub(super) fn capture() -> Result<Self> {
        Self::capture_locked(Selection::current_store()?)
    }

    pub(super) fn capture_locked(store: MutexGuard<'static, Option<KvHandleInfo>>) -> Result<Self> {
        Selection::lock(store, true)?.snapshot()
    }

    fn rejected(&self, reason: &str) -> IntentError {
        let entry = self.source.as_deref().unwrap_or("<no entry file>");
        IntentError::runtime_error(format!(
            "job worker initialization failed for '{entry}': {reason}"
        ))
    }

    pub(super) fn evaluate(&self) -> Result<(crate::interpreter::Interpreter, Vec<JobDefinition>)> {
        let replay = Replay {
            setup: self.clone(),
            selection: RefCell::new(None),
            policies_match: std::cell::Cell::new(true),
            paused: RwLock::default(),
            test: Arc::new(Mutex::new(self.testing.then(TestQueue::default))),
            definitions: RefCell::new(Vec::new()),
        };
        REPLAY.sync_scope(replay, || {
            let interp = create_job_interpreter(self.source.as_deref())?;
            REPLAY.with(|state| {
                let testing = state
                    .test
                    .lock()
                    .expect("private replay test queue")
                    .is_some();
                if state
                    .selection
                    .borrow()
                    .as_ref()
                    .is_some_and(|(_, other)| other.is_some())
                    || !state.policies_match.get()
                    || testing != self.testing
                {
                    return Err(self.rejected("replay queue configuration differs from the host"));
                }
                Ok((interp, state.definitions.take()))
            })
        })
    }

    // A host can learn a new job from a conditional declaration or import.
    // Commit only the successful admission's additions, never an old snapshot.
    pub(super) fn additions(&self, defs: Vec<JobDefinition>) -> Result<Option<Additions>> {
        if defs.is_empty() {
            return Ok(None);
        }
        self.additions_locked(defs, Selection::current_store()?)
            .map(Some)
    }

    pub(super) fn additions_locked(
        &self,
        defs: Vec<JobDefinition>,
        store: MutexGuard<'static, Option<KvHandleInfo>>,
    ) -> Result<Additions> {
        let selection = Selection::lock(store, false)?;
        if &selection.snapshot()? != self {
            return Err(self.rejected("job worker setup changed before registration"));
        }
        Ok(Additions {
            _selection: selection,
            defs,
        })
    }
}

pub(super) struct Additions {
    _selection: Selection,
    defs: Vec<JobDefinition>,
}
impl Additions {
    pub(super) fn publish(self) -> Result<()> {
        self.publish_if(|| true).map(|_| ())
    }

    pub(super) fn publish_if(self, allow: impl FnOnce() -> bool) -> Result<bool> {
        let mut jobs = JOB_RUNTIME
            .job_registry
            .write()
            .map_err(|_| IntentError::runtime_error("job registry lock poisoned"))?;
        if !allow() {
            return Ok(false);
        }
        for def in self.defs {
            jobs.entry(def.name.clone()).or_insert(def);
        }
        Ok(true)
    }
}

struct Replay {
    setup: Setup,
    selection: RefCell<Option<(QueueStore, Option<kv::OwnedKvHandle>)>>,
    policies_match: std::cell::Cell<bool>,
    paused: RwLock<HashSet<String>>,
    test: Arc<Mutex<Option<TestQueue>>>,
    definitions: RefCell<Vec<JobDefinition>>,
}

tokio::task_local! {
    static REPLAY: Replay;
}

pub(super) fn active() -> bool {
    REPLAY.try_with(|_| ()).is_ok()
}

pub(super) fn handle() -> Option<Value> {
    REPLAY
        .try_with(|state| match state.selection.borrow().as_ref() {
            Some((_, Some(store))) => store.value().clone(),
            _ => state.setup.store.to_value(),
        })
        .ok()
}

pub(super) fn stage(def: JobDefinition) -> Result<()> {
    if !JOB_RUNTIME
        .job_registry
        .read()
        .map_err(|_| IntentError::runtime_error("job registry lock poisoned"))?
        .contains_key(&def.name)
    {
        REPLAY.with(|state| state.definitions.borrow_mut().push(def));
    }
    Ok(())
}

// Setup may inspect A before selecting B, or catch an open failure and
// select B instead. Never report a successful selection until it is usable.
// Returning to the admitted store must reuse the actual handle (e.g. :memory:).
pub(super) fn configure(
    endpoint: &QueueStore,
    retention: HistoryRetention,
    lease: leases::Policy,
) -> Option<Result<Value>> {
    REPLAY
        .try_with(|state| {
            let mut selection = state.selection.borrow_mut();
            let reuse = match selection.as_ref() {
                Some((current, _)) => current.matches(endpoint)?,
                None => false,
            };
            if !reuse {
                // Compare repeated calls in source order. The first selection
                // need not match the host's final selection (A -> B -> A).
                let other = if &state.setup.store.endpoint == endpoint {
                    None
                } else {
                    Some(kv::open_replay_queue(&endpoint.url, endpoint.timeouts)?)
                };
                // Before the first explicit call the captured store is
                // already active and may have populated this private cache.
                if selection.is_some() || other.is_some() {
                    state
                        .paused
                        .write()
                        .expect("private replay pause cache")
                        .clear();
                }
                *selection = Some((endpoint.clone(), other));
            }
            state
                .policies_match
                .set(state.setup.retention == retention && state.setup.lease == lease);
            Ok(Value::ok(Value::Unit))
        })
        .ok()
}

// worker_status is best-effort. Keep the fallback scoped to this selection
// so neither a successful nor a failed refresh crosses the host boundary.
pub(super) fn with_pause_cache<T>(read: impl FnOnce(&RwLock<HashSet<String>>) -> T) -> T {
    if active() {
        REPLAY.with(|state| read(&state.paused))
    } else {
        read(&JOB_RUNTIME.paused_queues)
    }
}

pub(super) fn configure_testing() -> bool {
    REPLAY
        .try_with(|state| {
            *state.test.lock().expect("private replay test queue") = Some(TestQueue::default());
        })
        .is_ok()
}

// Test helpers can run while loading source. They must not see or consume
// captures owned by the caller, even if the worker replays testing mode.
pub(super) fn test_queue() -> Arc<Mutex<Option<TestQueue>>> {
    REPLAY
        .try_with(|state| state.test.clone())
        .unwrap_or_else(|_| JOB_RUNTIME.test_queue.clone())
}
