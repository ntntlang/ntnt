//! An unpublished pool owns only its staged workers and claim gates. A stop
//! invalidates this attempt, not a later start or a previously running pool.
use super::*;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

// Only for locks that may be held across I/O. Cancellation checks do not
// impose a deadline on a legitimate store open or a competing startup.
const WAKE: Duration = Duration::from_millis(50);
pub(crate) fn lock_for_start<T>(
    mutex: &Mutex<T>,
    stopped: impl Fn() -> bool,
) -> std::result::Result<Option<std::sync::MutexGuard<'_, T>>, ()> {
    while !stopped() {
        match mutex.try_lock() {
            Ok(guard) => return Ok((!stopped()).then_some(guard)),
            Err(std::sync::TryLockError::WouldBlock) => {
                #[cfg(test)]
                if let Some(f) = tests::startup::ON_CONTENTION.take() {
                    f();
                }
                std::thread::sleep(WAKE);
            }
            Err(std::sync::TryLockError::Poisoned(_)) => return Err(()),
        }
    }
    Ok(None)
}

// Runtime shutdown can race a caller waiting for the listener, before there
// is any registered task to cancel. Keep that caller invalid after shutdown
// returns, but permit a later embedded host to start again.
#[derive(Default)]
struct Shutdown {
    generation: u64,
    active: usize,
}
static SHUTDOWN: LazyLock<Mutex<Shutdown>> = LazyLock::new(Default::default);

pub(crate) struct Stopping;
pub(crate) fn begin_shutdown() -> Stopping {
    let mut shutdown = SHUTDOWN.lock().expect("job shutdown lock poisoned");
    shutdown.generation = shutdown.generation.wrapping_add(1);
    shutdown.active += 1;
    Stopping
}
impl Drop for Stopping {
    fn drop(&mut self) {
        SHUTDOWN.lock().expect("job shutdown lock poisoned").active -= 1;
    }
}

pub(super) struct Attempt<'a> {
    generation: u64,
    signal: &'a AtomicBool,
    pub(super) workers: Vec<Arc<CancelToken>>,
}

impl Drop for Attempt<'_> {
    fn drop(&mut self) {
        // Failure or cancellation. Do not join source replay: it may be in
        // application I/O. The worker releases its own slot when it exits.
        for worker in &self.workers {
            worker.cancel();
        }
    }
}

impl<'a> Attempt<'a> {
    pub(super) fn begin(signal: &'a AtomicBool) -> Option<Self> {
        let shutdown = SHUTDOWN.lock().expect("job shutdown lock poisoned");
        (shutdown.active == 0).then_some(Self {
            generation: shutdown.generation,
            signal,
            workers: Vec::new(),
        })
    }

    pub(super) fn caller_stopped(&self) -> bool {
        let generation = SHUTDOWN
            .lock()
            .expect("job shutdown lock poisoned")
            .generation;
        self.generation != generation
            || run_is_exiting()
            || self.signal.load(AtomicOrdering::Acquire)
            || is_current_task_cancelled()
    }

    pub(super) fn stopped(&self) -> bool {
        self.caller_stopped() || self.workers.iter().any(|worker| worker.is_cancelled())
    }

    pub(super) fn prepare(
        &self,
        args: &[Value],
    ) -> Result<Option<(Setup, crate::control_socket::Startup)>> {
        let options = control_options(args)?;
        if self.caller_stopped() {
            return Ok(None);
        }
        let Some(control) =
            crate::control_socket::start_unless_stopped(&options, || self.caller_stopped())
                .map_err(|error| IntentError::runtime_error(error.to_string()))?
        else {
            return Ok(None);
        };
        if self.caller_stopped() {
            return Ok(None);
        }
        let Some(store) = self.store()? else {
            return Ok(None);
        };
        Ok(Some((Setup::capture_locked(store)?, control)))
    }

    pub(super) fn store(
        &self,
    ) -> Result<Option<std::sync::MutexGuard<'static, Option<KvHandleInfo>>>> {
        lock_for_start(&JOB_RUNTIME.kv_handle_info, || self.stopped())
            .map_err(|_| IntentError::runtime_error("job store lock poisoned"))
    }

    pub(super) fn next(
        &self,
        reports: &Receiver<StartupReport>,
        deadline: Instant,
    ) -> Result<Option<Ready>> {
        loop {
            // Wake to observe independent cancellation tokens. A wakeup is
            // never a job deadline or a reason to fail a healthy worker.
            let remaining = deadline.saturating_duration_since(Instant::now());
            let report = reports.recv_timeout(remaining.min(WAKE));
            #[cfg(test)]
            if report.is_err() {
                if let Some(f) = tests::startup::ON_WAKE.take() {
                    f();
                }
            }
            match report {
                Ok(Ok(None)) => break,
                Ok(report) => return report.map_err(IntentError::runtime_error),
                Err(_) if self.stopped() => break,
                // A short tick may have expired before the thread was
                // rescheduled. Let recv_timeout inspect any queued report.
                Err(RecvTimeoutError::Timeout) if remaining > WAKE => continue,
                Err(error) => {
                    return Err(IntentError::runtime_error(format!(
                        "job worker initialization failed: {error}"
                    )))
                }
            }
        }
        // A failure could have arrived between the wakeup and the stop
        // observation. Never wait for another report during cancellation.
        for report in reports.try_iter() {
            report.map_err(IntentError::runtime_error)?;
        }
        Ok(None)
    }
}
