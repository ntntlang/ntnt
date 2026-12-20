//! The live maps are the sole membership list, including changes by scale.
//! When replaced or retired, move those tokens once to the outgoing owner.
//! Displacement by itself is not cancellation: async handles stay valid.
use super::*;
use std::sync::{MutexGuard, OnceLock};

type Workers = HashMap<String, Vec<Arc<CancelToken>>>;

#[derive(Default)]
pub(crate) struct Pool {
    detached: OnceLock<Workers>,
}

// Acquire the same locks, in the same order, for start, scale and retirement.
// Never wait for a listener or a worker while holding this guard.
pub(super) struct Membership<'a> {
    pub(super) ids: MutexGuard<'a, HashMap<String, Vec<u64>>>,
    pub(super) tokens: MutexGuard<'a, Workers>,
    pub(super) bands: MutexGuard<'a, Vec<BandConfig>>,
    pub(super) queues: MutexGuard<'a, Option<Vec<String>>>,
    owner: MutexGuard<'a, Option<Arc<Pool>>>,
}

impl JobRuntime {
    pub(super) fn membership(&self) -> Result<Membership<'_>> {
        self.lock_membership()
            .map_err(|_| IntentError::runtime_error("job pool membership lock poisoned"))
    }

    // Preserve poisoning on the entire snapshot: only teardown may take the
    // guards from an error. Startup and scale must not publish through it.
    fn lock_membership(&self) -> std::sync::LockResult<Membership<'_>> {
        fn lock<'a, T>(mutex: &'a Mutex<T>, poisoned: &mut bool) -> MutexGuard<'a, T> {
            mutex.lock().unwrap_or_else(|error| {
                *poisoned = true;
                error.into_inner()
            })
        }
        let mut poisoned = false;
        let live = Membership {
            ids: lock(&self.band_worker_task_ids, &mut poisoned),
            tokens: lock(&self.band_cancel_arcs, &mut poisoned),
            bands: lock(&self.active_bands, &mut poisoned),
            queues: lock(&self.active_queues, &mut poisoned),
            owner: lock(&self.active_pool, &mut poisoned),
        };
        if poisoned {
            Err(std::sync::PoisonError::new(live))
        } else {
            Ok(live)
        }
    }
}

impl Membership<'_> {
    fn detach(&mut self) {
        if let Some(previous) = self.owner.take() {
            let workers = std::mem::take(&mut *self.tokens);
            assert!(
                previous.detached.set(workers).is_ok(),
                "pool membership already detached"
            );
        }
    }

    pub(super) fn publish(
        mut self,
        ids: HashMap<String, Vec<u64>>,
        tokens: Workers,
        bands: Vec<BandConfig>,
        queues: Option<Vec<String>>,
    ) -> Arc<Pool> {
        let next = Arc::new(Pool::default());
        self.detach();
        *self.owner = Some(next.clone());
        *self.ids = ids;
        *self.tokens = tokens;
        *self.bands = bands;
        *self.queues = queues;
        next
    }
}

impl Pool {
    pub(super) fn cancel(self: &Arc<Self>) -> Result<()> {
        let mut result = Ok(());
        if self.detached.get().is_none() {
            let mut live = JOB_RUNTIME.lock_membership().unwrap_or_else(|error| {
                result = Err(IntentError::runtime_error(
                    "job pool membership lock poisoned during shutdown",
                ));
                error.into_inner()
            });
            // Replacement may have completed while we waited for these locks.
            if live
                .owner
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, self))
            {
                live.detach();
                live.ids.clear();
                live.bands.clear();
                *live.queues = None;
            }
        }
        let workers = self
            .detached
            .get()
            .expect("retiring pool must own its final membership");
        for worker in workers.values().flatten() {
            worker.cancel();
        }
        result
    }
}
