//! Job DSL module for NTNT
//!
//! Provides background job definitions, enqueue, status, and cancellation.
//!
//! ## KV Key Layout
//!
//! ```text
//! jobs:pending:<priority>:<timestamp>:<id>               →  job ID (immediate, ordered by enqueue time)
//! jobs:pending:<priority>:s<timestamp>:<id>              →  job ID (explicit not-before)
//! jobs:data:<id>                                          →  full job data map (type, queue, payload, status, etc.)
//! jobs:lease:<id>                                        →  durable ownership and execution phase
//! jobs:lease_due                                         →  bounded recovery index (backend-specific)
//! jobs:lease_auth:<id>                                   →  expiring Redis authorization, not recovery evidence
//! ```
//!
//! Priority is a 2-digit zero-padded integer (00-99). Lower = higher priority.
//! Named priorities: critical=05, high=25, normal=50 (default), low=85.
//! `list(kv, "jobs:pending:")` returns keys in lexicographic order.
//! Workers compare the heads of the immediate and scheduled subranges by
//! zero-padded timestamp within each priority. Only `s` keys have a time gate.
//! Priority is strict among eligible due jobs. Queue-specific lookups project
//! the original pending keys; ownership still requires the pending/job pair.
//! On Redis, when several workers are claiming at once,
//! claims pick among the oldest jobs of the head priority band instead of all
//! racing for the single oldest one, so start order within a band is
//! approximately (not strictly) FIFO under contention.
//!
//! Example usage:
//! ```ntnt
//! import { configure_queue, enqueue, job_status, cancel_job } from "std/jobs"
//!
//! configure_queue(map { "store": "sqlite:./jobs.db" })
//! let id = enqueue("SendEmail", map { "to": "alice@example.com" })
//! let status = job_status(id)
//! ```

use crate::ast::{Block, Parameter};
use crate::error::{IntentError, Result};
use crate::interpreter::{FunctionContract, RuntimeCapability, Value};
use crate::stdlib::concurrent::{
    check_task_limit, finalize_task, is_current_task_cancelled, sleep_cancellable, CancelToken,
    TaskStartGuard, CURRENT_CANCEL_TOKEN, RUNTIME,
};
use crate::stdlib::kv;
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

mod batch;
#[cfg(test)]
mod claim_tests;
mod history;
#[cfg(test)]
mod history_tests;
#[cfg(test)]
mod import_origin_tests;
#[cfg(test)]
mod lease_tests;
mod leases;
pub(crate) mod outcome;
#[cfg(test)]
mod outcome_tests;
#[cfg(test)]
mod persistence_tests;
mod reconciliation;
mod resolution;
pub(crate) use reconciliation::begin_cli_configuration;
pub use reconciliation::{job_reconciliation, with_reconciliation_config};
pub use resolution::{job_resolution, resolve_job};
mod status;
#[cfg(test)]
mod status_tests;
use history::HistoryRetention;
pub use status::{job_status_snapshot, jobs_status, DueWork, JobStatusSnapshot, RecoveryBacklog};

// ============================================================================
// Job Runtime — global singleton (mirrors ConcurrencyRuntime pattern)
// ============================================================================

/// Configuration for a single worker band.
///
/// Each band scans a contiguous range of priorities and spawns its own thread pool.
#[derive(Debug, Clone)]
pub struct BandConfig {
    /// Band name (e.g., "critical", "high", "normal", "low")
    pub name: String,
    /// Lower bound of priority range (inclusive, 0-99)
    pub min_priority: u8,
    /// Upper bound of priority range (inclusive, 0-99)
    pub max_priority: u8,
    /// Number of worker threads for this band
    pub concurrency: usize,
    /// Milliseconds between polls when queue is empty
    pub poll_interval_ms: u64,
}

impl BandConfig {
    /// Floor key for kv_claim: first key in this band's range.
    pub fn floor_key(&self) -> String {
        format!("jobs:pending:{:02}:", self.min_priority)
    }

    /// Ceiling key for kv_claim: upper bound of this band's priority range.
    ///
    /// This bounds priority only. The claim selector checks the timestamp
    /// within each priority before taking ownership.
    pub fn ceiling_key(&self) -> String {
        format!("jobs:pending:{:02}:~", self.max_priority)
    }
}

/// Rate limit parsed from a `rate: "N/interval"` job option.
#[derive(Debug, Clone)]
pub struct RateLimit {
    /// Maximum number of executions per window.
    pub count: u64,
    /// Window duration in seconds (1 for /second, 60 for /minute, 3600 for /hour).
    pub window_secs: u64,
}

/// Parse `"N/interval"` rate limit strings.
///
/// Supported intervals: `second`, `minute`, `hour`.
/// Returns `None` for invalid format (caller should error at registration time).
pub(crate) fn parse_rate_limit(s: &str) -> Option<RateLimit> {
    let (count_str, interval) = s.trim().split_once('/')?;
    let count: u64 = count_str.trim().parse().ok()?;
    if count == 0 {
        return None;
    }
    let window_secs = match interval.trim() {
        "second" => 1,
        "minute" => 60,
        "hour" => 3600,
        _ => return None,
    };
    Some(RateLimit { count, window_secs })
}

/// Default worker band configuration (used when work_jobs/work_async gets no "bands" option).
///
/// | Band     | Range | Workers | Poll  |
/// |----------|-------|---------|-------|
/// | critical | 0-9   | 4       | 1s    |
/// | high     | 10-39 | 3       | 2s    |
/// | normal   | 40-69 | 2       | 5s    |
/// | low      | 70-99 | 1       | 20s   |
pub fn default_bands() -> Vec<BandConfig> {
    vec![
        BandConfig {
            name: "critical".to_string(),
            min_priority: 0,
            max_priority: 9,
            concurrency: 4,
            poll_interval_ms: 1_000,
        },
        BandConfig {
            name: "high".to_string(),
            min_priority: 10,
            max_priority: 39,
            concurrency: 3,
            poll_interval_ms: 2_000,
        },
        BandConfig {
            name: "normal".to_string(),
            min_priority: 40,
            max_priority: 69,
            concurrency: 2,
            poll_interval_ms: 5_000,
        },
        BandConfig {
            name: "low".to_string(),
            min_priority: 70,
            max_priority: 99,
            concurrency: 1,
            poll_interval_ms: 20_000,
        },
    ]
}

/// A serializable job option value (Send + Sync safe, no Rc).
#[derive(Debug, Clone)]
pub enum JobOptionValue {
    Int(i64),
    Float(f64),
    String(String),
    Bool(bool),
}

impl JobOptionValue {
    /// Convert from a Value, returning None for non-serializable types.
    pub fn from_value(v: &Value) -> Option<Self> {
        match v {
            Value::Int(i) => Some(JobOptionValue::Int(*i)),
            Value::Float(f) => Some(JobOptionValue::Float(*f)),
            Value::String(s) => Some(JobOptionValue::String(s.clone())),
            Value::Bool(b) => Some(JobOptionValue::Bool(*b)),
            _ => None,
        }
    }

    /// Convert back to a Value.
    pub fn to_value(&self) -> Value {
        match self {
            JobOptionValue::Int(i) => Value::Int(*i),
            JobOptionValue::Float(f) => Value::Float(*f),
            JobOptionValue::String(s) => Value::String(s.clone()),
            JobOptionValue::Bool(b) => Value::Bool(*b),
        }
    }
}

/// A registered job definition from `job Name on queue { perform(...) { ... } }`.
#[derive(Debug, Clone)]
pub struct JobDefinition {
    /// Job name (e.g., "SendEmail")
    pub name: String,
    /// Queue name (e.g., "emails")
    pub queue: String,
    /// Options: retry count, timeout, etc. (Send + Sync safe).
    pub options: HashMap<String, JobOptionValue>,
    /// Parameters for the perform block (e.g., [to, body])
    pub perform_params: Vec<Parameter>,
    /// Optional contract (requires/ensures) for the perform block
    pub perform_contract: Option<FunctionContract>,
    /// Body of the perform block — executed by workers in a child scope of the worker interpreter
    pub perform_body: Block,
    /// Optional on_failure handler: (params, body)
    pub on_failure: Option<(Vec<Parameter>, Block)>,
}

impl JobDefinition {
    fn validate_options(&self) -> Result<()> {
        // Options are flattened into the durable record. They must never be
        // able to change the identity, scheduling or ownership of that record.
        if let Some(window) = self.options.get("unique") {
            if !matches!(window, JobOptionValue::Int(n) if *n > 0) {
                return Err(IntentError::type_error(format!(
                    "Job '{}': unique requires positive integer seconds",
                    self.name
                )));
            }
        }
        for key in self.options.keys() {
            if key.starts_with('_')
                || matches!(
                    key.as_str(),
                    "id" | "type"
                        | "queue"
                        | "payload"
                        | "status"
                        | "attempts"
                        | "band"
                        | "batch_id"
                        | "pending_key"
                        | "dedup_key"
                        | "claim_token"
                        | "worker_id"
                        | "execution_phase"
                        | "lease_expires_at_ms"
                        | "recovery_reason"
                        | "child_admissions"
                        | "recovered_at_ms"
                        | "created_at"
                        | "scheduled_at"
                        | "failed_at"
                        | "completed_at"
                        | "expired_at"
                        | "cancelled_at"
                        | "resolved_at_ms"
                        | "force_stopped_at"
                        | "dead_at"
                        | "retry_manually"
                        | "error"
                )
            {
                return Err(IntentError::runtime_error(format!(
                    "Job '{}': reserved job option '{key}'",
                    self.name
                )));
            }
        }
        Ok(())
    }
}

/// An enqueued job stored in the test queue (Send + Sync safe).
#[derive(Debug, Clone)]
pub struct EnqueuedJob {
    pub id: String,
    pub job_type: String,
    pub queue: String,
    /// Payload serialized as JSON string (avoids Value's Rc/Send issues).
    pub payload_json: String,
}

#[derive(Default)]
struct TestQueue {
    jobs: Vec<EnqueuedJob>,
    sealed: HashSet<String>,
}

/// Serializable KV handle info (Send + Sync safe, no Rc).
#[derive(Debug, Clone)]
struct KvHandleInfo {
    backend: String,
    url: String,
    store_id: i64,
}

impl KvHandleInfo {
    /// Reconstruct a Value::Map handle from the stored info.
    fn to_value(&self) -> Value {
        let mut handle = HashMap::new();
        handle.insert("_backend".to_string(), Value::String(self.backend.clone()));
        handle.insert("_url".to_string(), Value::String(self.url.clone()));
        handle.insert("_kv_store_id".to_string(), Value::Int(self.store_id));
        Value::Map(handle)
    }
}

/// Atomic counters for a single worker band.
pub struct BandStats {
    pub completed: std::sync::atomic::AtomicU64,
    pub failed: std::sync::atomic::AtomicU64,
    pub active: std::sync::atomic::AtomicU64,
    pub total_duration_ms: std::sync::atomic::AtomicU64,
}

impl BandStats {
    fn new() -> Self {
        BandStats {
            completed: std::sync::atomic::AtomicU64::new(0),
            failed: std::sync::atomic::AtomicU64::new(0),
            active: std::sync::atomic::AtomicU64::new(0),
            total_duration_ms: std::sync::atomic::AtomicU64::new(0),
        }
    }
}

/// Global job runtime state.
///
/// **Lock discipline:**
/// When acquiring multiple locks, always use this order:
///   1. `band_worker_task_ids`
///   2. `band_cancel_arcs`
///   3. `active_bands`
///   4. `active_queues`
///      Startup and scaling hold these together to publish a coherent pool. Status
///      snapshots task IDs and bands together, then releases them before reading stats.
///      Prefer acquiring one lock at a time (release before acquiring another).
///      When two locks must be held simultaneously (e.g., scale_workers), follow the order above.
pub struct JobRuntime {
    /// Registered job definitions: name -> definition.
    job_registry: RwLock<HashMap<String, JobDefinition>>,
    /// Lazy-init KV connection info (Send + Sync safe).
    kv_handle_info: Mutex<Option<KvHandleInfo>>,
    /// Default KV store URL (set by configure_queue, default "sqlite:./jobs.db").
    kv_url: Mutex<String>,
    /// TTLs applied by this process when a job enters a terminal state.
    history_retention: RwLock<HistoryRetention>,
    lease_policy: RwLock<leases::Policy>,
    /// Test queue: when Some, enqueue() collects here instead of writing to KV.
    test_queue: Mutex<Option<TestQueue>>,
    /// Per-band stats: map from band name to atomic counters.
    pub band_stats: RwLock<HashMap<String, Arc<BandStats>>>,
    /// Running worker task IDs per band (for scale_workers).
    pub band_worker_task_ids: Mutex<HashMap<String, Vec<u64>>>,
    /// Active band configurations (set at work_jobs/work_async startup).
    pub active_bands: Mutex<Vec<BandConfig>>,
    /// Cancel Arcs for active band workers — used by scale_workers to cancel excess threads.
    pub band_cancel_arcs: Mutex<HashMap<String, Vec<Arc<CancelToken>>>>,
    /// Queue filter active at worker startup — so scale_workers uses the same queue filter.
    pub active_queues: Mutex<Option<Vec<String>>>,
    /// Main source file path — set when a job is registered so workers can recreate a
    /// full interpreter (with imports and user functions) for each job execution.
    source_file: Mutex<Option<String>>,
    /// Last known pauses for status only; claims consult durable state.
    pub paused_queues: RwLock<HashSet<String>>,
    /// Process-wide lease-recovery gate. Any live worker may win each interval.
    recovery_gate: Mutex<RecoveryGate>,
}

struct RecoveryGate {
    next_at: std::time::Instant,
    in_flight: bool,
}

struct RecoveryPermit<'a> {
    runtime: &'a JobRuntime,
    finished: bool,
}

impl RecoveryPermit<'_> {
    fn finish(mut self, now: std::time::Instant, retry_soon: bool) {
        self.runtime.finish_recovery(now, retry_soon);
        self.finished = true;
    }
}

impl Drop for RecoveryPermit<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.runtime
                .finish_recovery(std::time::Instant::now(), true);
        }
    }
}

const DEFAULT_STORE: &str = "sqlite:./jobs.db";

impl JobRuntime {
    fn new() -> Self {
        JobRuntime {
            job_registry: RwLock::new(HashMap::new()),
            kv_handle_info: Mutex::new(None),
            kv_url: Mutex::new(DEFAULT_STORE.to_string()),
            history_retention: RwLock::new(HistoryRetention::default()),
            lease_policy: RwLock::new(leases::Policy::default()),
            test_queue: Mutex::new(None),
            band_stats: RwLock::new(HashMap::new()),
            band_worker_task_ids: Mutex::new(HashMap::new()),
            active_bands: Mutex::new(Vec::new()),
            band_cancel_arcs: Mutex::new(HashMap::new()),
            active_queues: Mutex::new(None),
            source_file: Mutex::new(None),
            paused_queues: RwLock::new(HashSet::new()),
            recovery_gate: Mutex::new(RecoveryGate {
                next_at: std::time::Instant::now(),
                in_flight: false,
            }),
        }
    }

    fn begin_recovery(&self, now: std::time::Instant) -> Option<RecoveryPermit<'_>> {
        let Ok(mut gate) = self.recovery_gate.try_lock() else {
            return None;
        };
        if gate.in_flight || now < gate.next_at {
            return None;
        }
        gate.in_flight = true;
        Some(RecoveryPermit {
            runtime: self,
            finished: false,
        })
    }

    fn finish_recovery(&self, now: std::time::Instant, retry_soon: bool) {
        let mut gate = self
            .recovery_gate
            .lock()
            .expect("job recovery gate lock poisoned");
        gate.in_flight = false;
        gate.next_at = now
            + if retry_soon {
                std::time::Duration::from_millis(25)
            } else {
                std::time::Duration::from_secs(5)
            };
    }

    /// Register a job definition. Idempotent — silently skips if a job with the
    /// same name is already registered (first registration wins). This is intentional:
    /// worker threads re-execute the .tnt file and hit job declarations again.
    pub fn register_job(&self, def: JobDefinition) -> Result<()> {
        def.validate_options()?;
        let mut registry = self.job_registry.write().map_err(|e| {
            IntentError::runtime_error(format!("Job registry lock poisoned: {}", e))
        })?;
        if registry.contains_key(&def.name) {
            // Idempotent: silently skip re-registration. Workers re-execute
            // the .tnt file, hitting job declarations again. First registration wins.
            return Ok(());
        }
        registry.insert(def.name.clone(), def);
        Ok(())
    }

    /// Register a job definition, overwriting any existing definition with the same name.
    ///
    /// Used by hot-reload (HotReload execution mode) to update perform bodies.
    /// Workers read definitions fresh via `get_job()` on each iteration, so updated
    /// perform blocks take effect on the next job run. Workers always see either the
    /// old or new definition, never a missing one.
    ///
    /// Note: workers cache their interpreter at startup, so new imports or helper
    /// functions in the updated definition won't be available until workers restart.
    pub fn register_job_overwrite(&self, def: JobDefinition) -> Result<()> {
        def.validate_options()?;
        let mut registry = self.job_registry.write().map_err(|e| {
            IntentError::runtime_error(format!("Job registry lock poisoned: {}", e))
        })?;
        registry.insert(def.name.clone(), def);
        Ok(())
    }

    /// Set the main source file path (called when a job is registered).
    ///
    /// Panics if the mutex is poisoned — this indicates a prior panic in a
    /// critical path and the runtime is in an unrecoverable state.
    pub fn set_source_file(&self, path: String) {
        let mut sf = self
            .source_file
            .lock()
            .expect("Job source_file lock poisoned");
        *sf = Some(path);
    }

    /// Get the main source file path, if set.
    ///
    /// Panics if the mutex is poisoned — workers must not silently fall back
    /// to a bare interpreter when the lock is in an unrecoverable state.
    pub fn get_source_file(&self) -> Option<String> {
        self.source_file
            .lock()
            .expect("Job source_file lock poisoned")
            .clone()
    }

    /// Look up a job definition by name.
    pub fn get_job(&self, name: &str) -> Result<Option<JobDefinition>> {
        let registry = self.job_registry.read().map_err(|e| {
            IntentError::runtime_error(format!("Job registry lock poisoned: {}", e))
        })?;
        Ok(registry.get(name).cloned())
    }

    /// Get or lazily initialize the KV handle.
    ///
    /// Get (or lazily create) the KV handle for job storage.
    ///
    /// Holds the kv_handle_info lock across the entire init to prevent the
    /// TOCTOU race where two concurrent callers both see None, both call
    /// open_kv(), and end up with different store_ids (especially fatal with
    /// sqlite::memory: where each open creates a separate in-memory DB).
    pub fn get_or_init_kv(&self) -> Result<Value> {
        if let Some(reader) = reconciliation::cli_reader(None) {
            return reader;
        }
        let mut info = self.kv_handle_info.lock().map_err(|e| {
            IntentError::runtime_error(format!("Job KV handle lock poisoned: {}", e))
        })?;

        self.init_locked(&mut info)
    }

    fn init_locked(&self, info: &mut Option<KvHandleInfo>) -> Result<Value> {
        if let Some(h) = info.as_ref() {
            return Ok(h.to_value());
        }

        // Clone URL under its own lock, then drop
        let url = {
            let url_guard = self.kv_url.lock().map_err(|e| {
                IntentError::runtime_error(format!("Job KV URL lock poisoned: {}", e))
            })?;
            url_guard.clone()
        }; // drop kv_url lock

        // Open KV connection (holds kv_handle_info lock during I/O —
        // acceptable because this only happens once per URL change)
        let kv_handle_value = kv::open_kv(&url)?;
        kv::job_leases::require_supported_server(&kv_handle_value)?;
        let handle_info = extract_kv_handle_info(&kv_handle_value)?;

        // Store result (still under same lock — no race window)
        *info = Some(handle_info);

        Ok(kv_handle_value)
    }

    /// Get or create band stats for a given band name.
    pub fn get_or_create_band_stats(&self, band_name: &str) -> Arc<BandStats> {
        // Try read first
        if let Ok(stats_map) = self.band_stats.read() {
            if let Some(stats) = stats_map.get(band_name) {
                return Arc::clone(stats);
            }
        }
        // Create under write lock
        if let Ok(mut stats_map) = self.band_stats.write() {
            stats_map
                .entry(band_name.to_string())
                .or_insert_with(|| Arc::new(BandStats::new()))
                .clone()
        } else {
            // Fallback: create a new untracked stats object
            Arc::new(BandStats::new())
        }
    }

    #[cfg(all(test, unix))]
    pub(crate) fn hold_test_store(&self) -> impl Drop + '_ {
        self.kv_handle_info.lock().unwrap()
    }

    /// Reset the runtime (for testing).
    #[cfg(test)]
    pub fn reset(&self) {
        *CURRENT_POOL.lock().unwrap() = None;
        *self.history_retention.write().unwrap() = HistoryRetention::default();
        *self.lease_policy.write().unwrap() = leases::Policy::default();
        if let Ok(mut reg) = self.job_registry.write() {
            reg.clear();
        }
        if let Ok(mut h) = self.kv_handle_info.lock() {
            *h = None;
        }
        if let Ok(mut url) = self.kv_url.lock() {
            *url = DEFAULT_STORE.to_string();
        }
        if let Ok(mut tq) = self.test_queue.lock() {
            *tq = None;
        }
        if let Ok(mut s) = self.band_stats.write() {
            s.clear();
        }
        if let Ok(mut ids) = self.band_worker_task_ids.lock() {
            ids.clear();
        }
        if let Ok(mut ab) = self.active_bands.lock() {
            ab.clear();
        }
        if let Ok(mut a) = self.band_cancel_arcs.lock() {
            a.clear();
        }
        if let Ok(mut aq) = self.active_queues.lock() {
            *aq = None;
        }
        if let Ok(mut sf) = self.source_file.lock() {
            *sf = None;
        }
        if let Ok(mut pq) = self.paused_queues.write() {
            pq.clear();
        }
    }
}

pub static JOB_RUNTIME: LazyLock<JobRuntime> = LazyLock::new(JobRuntime::new);

// ============================================================================
// Batch Runtime — in-memory state for open (unsealed) batches
// ============================================================================

/// Result of an enqueue operation, distinguishing new jobs from dedup collisions.
/// Used by `enqueue_into()` to roll back batch counters on dedup.
#[derive(Debug)]
enum EnqueueResult {
    /// A new job was created and written to KV.
    Created(String),
    /// In-memory test capture is not durable publication.
    Captured(String),
    /// A dedup collision occurred — the returned ID is the existing job.
    Deduplicated(String),
}

#[derive(Clone)]
struct BufferedJob {
    job_type: String,
    /// Payload serialized as JSON — avoids Value's Rc/Send issues (mirrors EnqueuedJob).
    payload_json: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BatchStatus {
    /// Batch is open — enqueues are accepted.
    Open,
    /// Batch is being sealed — no more enqueues, KV flush in progress.
    Sealing,
}

#[derive(Clone)]
struct BatchState {
    id: String,
    name: String,
    /// Names of callbacks that were provided ("on_success", "on_complete", "on_death").
    /// Registration is accepted for compatibility. No closures are persisted.
    #[allow(dead_code)]
    callback_names: Vec<String>,
    buffered: Vec<BufferedJob>,
    created_at: String,
    status: BatchStatus,
}

pub(crate) struct BatchRuntime {
    batches: Mutex<HashMap<String, BatchState>>,
}

impl BatchRuntime {
    fn new() -> Self {
        BatchRuntime {
            batches: Mutex::new(HashMap::new()),
        }
    }

    #[cfg(test)]
    pub(crate) fn reset(&self) {
        match self.batches.lock() {
            Ok(mut b) => b.clear(),
            Err(e) => {
                eprintln!(
                    "[WARN] BatchRuntime::reset(): mutex poisoned, clearing anyway: {}",
                    e
                );
                let mut b = e.into_inner();
                b.clear();
            }
        }
    }
}

pub(crate) static BATCH_RUNTIME: LazyLock<BatchRuntime> = LazyLock::new(BatchRuntime::new);

// Thread-local batch ID context for batch_id() — set by worker loop before
// execute_in_worker(), read by batch_id() stdlib function.
thread_local! {
    static CURRENT_BATCH_ID: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// RAII guard that unconditionally clears CURRENT_BATCH_ID on drop.
/// Guarantees cleanup even on panic (panic=unwind) or early return.
struct BatchIdGuard;

impl Drop for BatchIdGuard {
    fn drop(&mut self) {
        CURRENT_BATCH_ID.with(|c| *c.borrow_mut() = None);
    }
}

/// Extract KvHandleInfo from a Value::Map returned by kv::open_kv.
fn extract_kv_handle_info(handle: &Value) -> Result<KvHandleInfo> {
    match handle {
        Value::Map(m) => {
            let backend = match m.get("_backend") {
                Some(Value::String(s)) => s.clone(),
                _ => "unknown".to_string(),
            };
            let url = match m.get("_url") {
                Some(Value::String(s)) => s.clone(),
                _ => String::new(),
            };
            let store_id = match m.get("_kv_store_id") {
                Some(Value::Int(i)) => *i,
                _ => 0,
            };
            Ok(KvHandleInfo {
                backend,
                url,
                store_id,
            })
        }
        _ => Err(IntentError::runtime_error(
            "Expected KV handle map".to_string(),
        )),
    }
}

// ============================================================================
// Helper: zero-padded timestamp for lexicographic ordering
// ============================================================================

/// Build batch metadata map with common fields used for tracking job batches.
/// Caller is responsible for updating status-specific fields (e.g. fired flags, timestamps).
fn build_batch_meta(
    batch_id: &str,
    name: &str,
    created_at: &str,
    status: &str,
    total: i64,
    pending: i64,
) -> HashMap<String, Value> {
    let mut meta = HashMap::new();
    meta.insert("id".to_string(), Value::String(batch_id.to_string()));
    meta.insert("name".to_string(), Value::String(name.to_string()));
    meta.insert("status".to_string(), Value::String(status.to_string()));
    meta.insert("total".to_string(), Value::Int(total));
    meta.insert("pending".to_string(), Value::Int(pending));
    meta.insert("succeeded".to_string(), Value::Int(0));
    meta.insert("dead".to_string(), Value::Int(0));
    meta.insert("cancelled".to_string(), Value::Int(0));
    meta.insert("fired_success".to_string(), Value::Bool(false));
    meta.insert("fired_complete".to_string(), Value::Bool(false));
    meta.insert("fired_death".to_string(), Value::Bool(false));
    meta.insert(
        "created_at".to_string(),
        Value::String(created_at.to_string()),
    );
    meta.insert("sealed_at".to_string(), Value::none());
    meta.insert("completed_at".to_string(), Value::none());
    meta
}

/// Enqueue a `_BatchCallback` job with a deterministic ID for the given callback type.
///
/// The job ID is `cb-<batch_id>-<callback_type>` so that retried fires (which
/// should never happen given the `fired_*` guards, but could in theory due to
/// KV write failures) are deduped at the pending-key level.  The payload carries
/// the full batch status snapshot so Phase 3 closures can act on it without an
/// extra KV round-trip.
///
/// Registration of `_BatchCallback` is done lazily here so the function is
/// self-contained regardless of whether `init()` was called (e.g., in tests
/// that construct the worker loop directly).
fn fire_batch_callback(
    batch_id: &str,
    callback_type: &str,
    batch_status: &HashMap<String, Value>,
) -> Result<()> {
    // Idempotent registration — first call wins, subsequent are no-ops.
    let _ = JOB_RUNTIME.register_job(JobDefinition {
        name: "_BatchCallback".to_string(),
        queue: "_batch_callbacks".to_string(),
        options: HashMap::new(),
        perform_params: vec![],
        perform_contract: None,
        perform_body: crate::ast::Block { statements: vec![] },
        on_failure: None,
    });

    // Build payload: batch status snapshot + routing fields.
    let mut payload = batch_status.clone();
    payload.insert("batch_id".to_string(), Value::String(batch_id.to_string()));
    payload.insert(
        "callback_type".to_string(),
        Value::String(callback_type.to_string()),
    );

    let cb_job_id = format!("cb-{}-{}", batch_id, callback_type);

    // Idempotent enqueue: if the callback job data already exists (from a prior
    // attempt), skip — avoids duplicate pending keys for the same callback.
    let data_key = format!("jobs:data:{}", cb_job_id);
    let kv_handle = JOB_RUNTIME.get_or_init_kv()?;
    // History may have expired. Existing batch coordination, not the history
    // record, remains authoritative about callbacks already dispatched.
    let flag = format!("jobs:batch:{batch_id}:fired:{callback_type}");
    let meta_flag = format!("fired_{}", callback_type.trim_start_matches("on_"));
    if matches!(kv::kv_get(&kv_handle, &flag)?, Value::Bool(true))
        || matches!(batch_status.get(&meta_flag), Some(Value::Bool(true)))
    {
        return Ok(());
    }
    if let Ok(Value::Map(_)) = kv::kv_get(&kv_handle, &data_key) {
        // Already enqueued — no-op.
        return Ok(());
    }

    enqueue_internal(
        "_BatchCallback",
        Value::Map(payload),
        &timestamp_key(),
        None,
        None,
        Some(&cb_job_id),
    )?;

    // Emit only after enqueue succeeds — avoids false-positive events when
    // the callback job fails to enqueue but fired_* is already set in metadata.
    eprintln!(
        "[ntnt] batch '{}': firing callback '{}'",
        batch_id, callback_type
    );
    emit_job_event(
        "batch.callback.fired",
        &[
            ("batch_id", Value::String(batch_id.to_string())),
            ("callback_type", Value::String(callback_type.to_string())),
            ("job_id", Value::String(cb_job_id.clone())),
        ],
    );

    Ok(())
}

fn try_fire_batch_callback(
    batch_id: &str,
    callback_type: &str,
    meta_snapshot: &Option<HashMap<String, Value>>,
) -> bool {
    if let Some(ref snap) = meta_snapshot {
        if let Ok(()) = fire_batch_callback(batch_id, callback_type, snap) {
            return true;
        }
        eprintln!(
            "[ntnt] warning: failed to enqueue {} callback for batch '{}'",
            callback_type, batch_id
        );
    }
    false
}

/// New batches commit membership with the job. Never mix this protocol
/// with the split counters of a batch that predates this writer.
///
/// Returns `Ok(job_id)` on success, or an error if the batch doesn't exist,
/// is complete, or is closed.
fn enqueue_to_sealed_batch(batch_id: &str, job_name: &str, payload: Value) -> Result<String> {
    reject_secret_job_payload(&payload)?;

    // Step 1: Validate job type is registered (before any KV access).
    let job_def = JOB_RUNTIME.get_job(job_name)?.ok_or_else(|| {
        IntentError::runtime_error(format!(
            "Unknown job type '{}' — define it with a job block before enqueueing",
            job_name
        ))
    })?;

    let kv_handle = JOB_RUNTIME.get_or_init_kv()?;
    let meta_key = format!("jobs:batch:{}", batch_id);

    // Existing unversioned batches keep their legacy protocol until drained.
    let meta_total = match kv::kv_get(&kv_handle, &meta_key)? {
        Value::Map(m) if kv::job_leases::batch::current(&m) => {
            return batch::add(&kv_handle, batch_id, &job_def, payload)
        }
        Value::Map(m) => {
            let status = match m.get("status") {
                Some(Value::String(s)) => s.clone(),
                _ => {
                    return Err(IntentError::runtime_error(format!(
                        "batch '{}' has missing or invalid status",
                        batch_id
                    )));
                }
            };
            if status == "complete" {
                return Err(IntentError::runtime_error(format!(
                    "batch '{}' is complete — cannot add jobs after all jobs have reached terminal state",
                    batch_id
                )));
            }
            if status != "sealing" && status != "sealed" {
                return Err(IntentError::runtime_error(format!(
                    "batch '{}' has status '{}' — dynamic adds only allowed for sealing/sealed batches",
                    batch_id, status
                )));
            }
            // Extract metadata total for legacy counter seeding below.
            match m.get("total") {
                Some(Value::Int(n)) => *n,
                _ => 0,
            }
        }
        _ => {
            return Err(IntentError::runtime_error(format!(
                "batch '{}' not found — it may have expired or the ID is invalid",
                batch_id
            )));
        }
    };

    // Step 3: Pre-check dedup BEFORE any counter mutation.
    // If this job type has a `unique` option and the dedup key already exists,
    // return the existing job ID immediately — no counters touched, no rollback
    // needed, no risk of absorbing a concurrent completion decrement.
    let unique_secs = match job_def.options.get("unique") {
        Some(JobOptionValue::Int(n)) if *n > 0 => Some(*n),
        _ => None,
    };
    if let Some(_ttl) = unique_secs {
        let pjson = serde_json::to_string(&crate::stdlib::kv::value_to_json_public(&payload))
            .map_err(|e| {
                IntentError::runtime_error(format!(
                    "Failed to serialize payload for dedup hash: {}",
                    e
                ))
            })?;
        let mut hasher = Sha256::new();
        // Include batch_id so dedup is scoped per-batch (matches enqueue_internal_with_def).
        hasher.update(format!("{}:{}:{}", job_name, batch_id, pjson).as_bytes());
        let full_hash = format!("{:x}", hasher.finalize());
        let dedup_key = format!("jobs:unique:{}:{}", job_name, &full_hash[..32]);

        // If the dedup key exists and references a live (non-terminal) job,
        // this is a duplicate — return the existing ID without touching counters.
        if let Ok(Value::String(existing_id)) = kv::kv_get(&kv_handle, &dedup_key) {
            let data_key = format!("jobs:data:{}", existing_id);
            let is_terminal = match kv::kv_get(&kv_handle, &data_key) {
                Ok(Value::Map(data)) => match data.get("status") {
                    Some(Value::String(s)) => {
                        matches!(s.as_str(), "cancelled" | "dead" | "expired" | "failed")
                    }
                    _ => true,
                },
                _ => false,
            };
            if !is_terminal {
                return Ok(existing_id);
            }
        }
    }

    let counter_prefix = format!("jobs:batch:{}:counter", batch_id);

    // Step 4: Seed counter:total for legacy Phase 2 batches.
    // Phase 2 batches don't have counter:total — kv_incr on a missing key
    // initializes to 1, not metadata.total+1. Seed with kv_set_nx so the
    // first increment produces the correct value. No-op if already set.
    let _ = kv::kv_set_nx(
        &kv_handle,
        &format!("{}:total", counter_prefix),
        &Value::Int(meta_total),
        Some(30 * 24 * 3600),
    );

    // Step 5: Increment counters BEFORE checking closed flag.
    // This legacy compensation cannot fence concurrent closure.
    kv::kv_incr(&kv_handle, &format!("{}:pending", counter_prefix), 1).map_err(|e| {
        IntentError::runtime_error(format!(
            "batch '{}' pending counter increment failed: {}",
            batch_id, e
        ))
    })?;
    kv::kv_incr(&kv_handle, &format!("{}:total", counter_prefix), 1).map_err(|e| {
        // Roll back pending on total increment failure.
        let _ = kv::kv_incr(&kv_handle, &format!("{}:pending", counter_prefix), -1);
        IntentError::runtime_error(format!(
            "batch '{}' total counter increment failed: {}",
            batch_id, e
        ))
    })?;

    // Step 6: Check closed flag AFTER incrementing counters.
    // If closed, roll back and return error. The batch completed between our
    // metadata read and counter increment — our increment is stale.
    let closed_key = format!("jobs:batch:{}:closed", batch_id);
    match kv::kv_get(&kv_handle, &closed_key) {
        Ok(Value::Bool(true)) => {
            rollback_batch_counters(&kv_handle, &counter_prefix);
            return Err(IntentError::runtime_error(format!(
                "batch '{}' is closing — a completion callback is in flight, cannot add jobs",
                batch_id
            )));
        }
        Ok(_) => {} // Key missing (Unit) or false — batch is open, proceed
        Err(e) => {
            rollback_batch_counters(&kv_handle, &counter_prefix);
            return Err(IntentError::runtime_error(format!(
                "batch '{}' closed flag check failed: {} — refusing to add jobs during KV error",
                batch_id, e
            )));
        }
    }

    // Step 7: Write job to KV.
    let result = enqueue_internal_with_def(
        &job_def,
        job_name,
        payload,
        &timestamp_key(),
        None,
        Some(batch_id),
        None,
    );

    match result {
        Ok(EnqueueResult::Created(job_id) | EnqueueResult::Captured(job_id)) => Ok(job_id),
        Ok(EnqueueResult::Deduplicated(existing_id)) => {
            // Dedup collision (shouldn't happen after pre-check, but defensive).
            rollback_batch_counters(&kv_handle, &counter_prefix);
            Ok(existing_id)
        }
        Err(e) => {
            rollback_batch_counters(&kv_handle, &counter_prefix);
            Err(e)
        }
    }
}

fn rollback_batch_counters(kv_handle: &Value, counter_prefix: &str) {
    let _ = kv::kv_incr(kv_handle, &format!("{}:pending", counter_prefix), -1);
    let _ = kv::kv_incr(kv_handle, &format!("{}:total", counter_prefix), -1);
}

/// Update batch counters when a job reaches a terminal state.
///
/// Called from every terminal path in the worker loop and from `cancel_job_by_id`.
/// `terminal_type` is one of `"succeeded"`, `"dead"`, or `"cancelled"`.
///
/// **Idempotency**: uses a done-set (`jobs:batch:<bid>:done:<job_id>`) to guard
/// against double-counting if the same terminal event is processed twice (e.g.,
/// due to a KV write failure followed by a retry).  `kv_set_nx` is atomic, so
/// only the first call for a given job ID updates the counters.
///
/// **Callback conditions** (checked after counter update):
/// - `on_death`   — first job death in the batch (`dead` transitions 0 → 1)
/// - `on_complete` — all jobs finished (`pending` reaches 0)
/// - `on_success`  — all finished AND none dead or cancelled
fn update_batch_on_terminal(
    kv_handle: &Value,
    job_data: &HashMap<String, Value>,
    job_id: &str,
    terminal_type: &str,
) -> Result<()> {
    // Fast exit: not a batch job.
    let batch_id = match job_data.get("batch_id") {
        Some(Value::String(s)) => s.clone(),
        _ => return Ok(()),
    };

    if kv::job_leases::batch::current(job_data) {
        return batch::report(kv_handle, &batch_id, job_id);
    }
    // Reject unknown terminal types early — a bug in the caller shouldn't
    // silently corrupt batch counters by decrementing pending without
    // incrementing any terminal counter.
    if !matches!(terminal_type, "succeeded" | "dead" | "cancelled") {
        return Err(IntentError::runtime_error(format!(
            "update_batch_on_terminal: unknown terminal_type '{}' for batch '{}' job '{}'",
            terminal_type, batch_id, job_id
        )));
    }

    // 30-day TTL for done-set and fired-flag keys (matches batch retention).
    let batch_ttl = Some(30 * 24 * 3600);

    // Claim the done-set slot atomically.  If the slot already exists, another
    // terminal event for this job already updated the counters — skip.
    let done_key = format!("jobs:batch:{}:done:{}", batch_id, job_id);
    let claimed =
        kv::kv_set_nx(kv_handle, &done_key, &Value::Bool(true), batch_ttl).map_err(|e| {
            IntentError::runtime_error(format!(
                "batch done-set check failed for batch '{}' job '{}': {}",
                batch_id, job_id, e
            ))
        })?;
    if !claimed {
        return Ok(());
    }

    // --- Atomic counter updates via kv_incr ---
    // Each counter lives in its own KV key so concurrent workers can't race
    // on a shared metadata map. kv_incr is atomic per-call. Errors propagate
    // rather than silently becoming 0 (which would falsely trigger on_complete).
    let counter_prefix = format!("jobs:batch:{}:counter", batch_id);

    // Read total from atomic counter key (not metadata) — dynamic adds
    // increment counter:total, making the metadata total stale.
    let meta_key = format!("jobs:batch:{}", batch_id);
    let total_jobs = match kv::kv_get(kv_handle, &format!("{}:total", counter_prefix)) {
        Ok(Value::Int(n)) => n,
        _ => {
            // Counter key missing — fall back to metadata total for
            // backwards compatibility with batches sealed before Phase 3.
            match kv::kv_get(kv_handle, &meta_key) {
                Ok(Value::Map(ref m)) => match m.get("total") {
                    Some(Value::Int(n)) => *n,
                    _ => 0,
                },
                _ => {
                    let _ = kv::kv_del(kv_handle, &done_key);
                    eprintln!(
                        "[ntnt] warning: batch metadata not found for batch '{}' (job '{}'), released done-set",
                        batch_id, job_id
                    );
                    return Ok(());
                }
            }
        }
    };

    // Ensure counter keys exist (handles race where worker runs before seal()
    // finishes initializing counters). kv_set_nx is a no-op if already set.
    // Note: counter:total must be initialized to total_jobs (from metadata),
    // not 0 — legacy Phase 1-2 batches don't have counter:total, and
    // initializing to 0 would break on_success (succeeded can never == 0 for
    // a non-empty batch) and make batch_status() report total: 0.
    for suffix in &["pending", "succeeded", "dead", "cancelled"] {
        let _ = kv::kv_set_nx(
            kv_handle,
            &format!("{}:{}", counter_prefix, suffix),
            &Value::Int(0),
            batch_ttl,
        );
    }
    let _ = kv::kv_set_nx(
        kv_handle,
        &format!("{}:total", counter_prefix),
        &Value::Int(total_jobs),
        batch_ttl,
    );

    let pending_raw =
        kv::kv_incr(kv_handle, &format!("{}:pending", counter_prefix), -1).map_err(|e| {
            IntentError::runtime_error(format!(
                "batch pending counter failed for batch '{}': {}",
                batch_id, e
            ))
        })?;
    // Correct KV on underflow so the authoritative counter stays non-negative.
    // Underflow indicates metadata drift (e.g., counter initialized at 0 before
    // seal set the real value) — don't trigger callbacks in this case.
    let new_pending = if pending_raw < 0 {
        let _ = kv::kv_set(
            kv_handle,
            &format!("{}:pending", counter_prefix),
            &Value::Int(0),
            None,
        );
        0
    } else {
        pending_raw
    };
    // If pending went negative, something is wrong — skip callback firing.
    let pending_underflow = pending_raw < 0;

    // Increment the terminal counter. kv_incr returns the value AFTER increment,
    // so new_dead==1 means this worker caused the 0→1 transition.
    let (new_dead, new_succeeded, new_cancelled) = match terminal_type {
        "dead" => {
            let d =
                kv::kv_incr(kv_handle, &format!("{}:dead", counter_prefix), 1).map_err(|e| {
                    IntentError::runtime_error(format!(
                        "batch dead counter failed for batch '{}': {}",
                        batch_id, e
                    ))
                })?;
            (d, 0, 0)
        }
        "succeeded" => {
            let s = kv::kv_incr(kv_handle, &format!("{}:succeeded", counter_prefix), 1).map_err(
                |e| {
                    IntentError::runtime_error(format!(
                        "batch succeeded counter failed for batch '{}': {}",
                        batch_id, e
                    ))
                },
            )?;
            (0, s, 0)
        }
        "cancelled" => {
            let c = kv::kv_incr(kv_handle, &format!("{}:cancelled", counter_prefix), 1).map_err(
                |e| {
                    IntentError::runtime_error(format!(
                        "batch cancelled counter failed for batch '{}': {}",
                        batch_id, e
                    ))
                },
            )?;
            (0, 0, c)
        }
        _ => unreachable!(), // validated above
    };

    // --- Callback conditions ---
    // on_death:    new_dead==1 means this worker caused the 0→1 transition.
    // on_complete: new_pending==0 means this worker brought pending to zero.
    // on_success:  succeeded==total is race-free — if every job succeeded,
    //              there's no room for dead/cancelled. Avoids the TOCTOU race
    //              of reading dead/cancelled as separate non-atomic KV gets.
    let mut fire_death = terminal_type == "dead" && new_dead == 1;
    let mut fire_complete = new_pending == 0 && !pending_underflow;
    let mut fire_success =
        fire_complete && terminal_type == "succeeded" && new_succeeded == total_jobs;

    // Set closed flag atomically BEFORE firing callbacks.
    // Only the worker that sets this flag proceeds with callbacks.
    // enqueue_into() checks this flag to reject dynamic adds after completion.
    let did_close = if fire_complete {
        let closed_key = format!("jobs:batch:{}:closed", batch_id);
        let we_closed = kv::kv_set_nx(kv_handle, &closed_key, &Value::Bool(true), batch_ttl)
            .map_err(|e| {
                IntentError::runtime_error(format!(
                    "batch '{}' closed flag set failed: {}",
                    batch_id, e
                ))
            })?;
        if !we_closed {
            // Another worker already closed — skip callbacks but still
            // update metadata so batch_status() shows correct state.
            fire_complete = false;
            fire_death = false;
            fire_success = false;
        }
        we_closed
    } else {
        false
    };
    // --- Callback firing: enqueue FIRST, then set fired flags ---
    // This ordering is safe because:
    //   - fire_batch_callback checks if jobs:data:<cb_id> exists → skip if present (idempotent enqueue)
    //   - kv_set_nx on fired flags → only first writer wins (idempotent flag)
    // If we crash after enqueue but before flag-set, the next worker retries:
    //   - enqueue sees existing job data → skip (no duplicate)
    //   - kv_set_nx wins → flag set, self-healed
    // If enqueue fails, fired flag is never set → next worker retries the whole thing.
    // Result: reliable exactly-once delivery with automatic retry.

    // Build a metadata snapshot for callback payloads.
    let meta_snapshot = if fire_death || fire_complete || fire_success {
        match kv::kv_get(kv_handle, &meta_key) {
            Ok(Value::Map(m)) => Some(m),
            _ => None,
        }
    } else {
        None
    };

    let fired_prefix = format!("jobs:batch:{}:fired", batch_id);

    // Step 1: Enqueue callback jobs (idempotent via jobs:data existence check).
    let mut did_fire_death = false;
    let mut did_fire_complete = false;
    let mut did_fire_success = false;

    // Emit lifecycle events on state transitions, independent of callback
    // enqueue success. This ensures observability even if KV metadata read
    // fails or callback enqueueing errors — events are unconditional like
    // batch.created and batch.sealed.
    if fire_death {
        emit_job_event(
            "batch.death",
            &[("batch_id", Value::String(batch_id.clone()))],
        );
        did_fire_death = try_fire_batch_callback(&batch_id, "on_death", &meta_snapshot);
    }
    if fire_complete {
        emit_job_event(
            "batch.complete",
            &[("batch_id", Value::String(batch_id.clone()))],
        );
        did_fire_complete = try_fire_batch_callback(&batch_id, "on_complete", &meta_snapshot);
    }
    if fire_success {
        emit_job_event(
            "batch.succeeded",
            &[("batch_id", Value::String(batch_id.clone()))],
        );
        did_fire_success = try_fire_batch_callback(&batch_id, "on_success", &meta_snapshot);
    }

    // Step 2: Set fired flags AFTER successful enqueue (or skip if enqueue failed).
    if did_fire_death {
        let _ = kv::kv_set_nx(
            kv_handle,
            &format!("{}:on_death", fired_prefix),
            &Value::Bool(true),
            batch_ttl,
        );
    }
    if did_fire_complete {
        let _ = kv::kv_set_nx(
            kv_handle,
            &format!("{}:on_complete", fired_prefix),
            &Value::Bool(true),
            batch_ttl,
        );
    }
    if did_fire_success {
        let _ = kv::kv_set_nx(
            kv_handle,
            &format!("{}:on_success", fired_prefix),
            &Value::Bool(true),
            batch_ttl,
        );
    }

    // --- Update metadata map with authoritative counter values ---
    if let Ok(Value::Map(mut meta)) = kv::kv_get(kv_handle, &meta_key) {
        meta.insert("pending".to_string(), Value::Int(new_pending));
        let all_dead = match kv::kv_get(kv_handle, &format!("{}:dead", counter_prefix)) {
            Ok(Value::Int(n)) => n,
            _ => new_dead,
        };
        let all_succeeded = match kv::kv_get(kv_handle, &format!("{}:succeeded", counter_prefix)) {
            Ok(Value::Int(n)) => n,
            _ => new_succeeded,
        };
        let all_cancelled = match kv::kv_get(kv_handle, &format!("{}:cancelled", counter_prefix)) {
            Ok(Value::Int(n)) => n,
            _ => new_cancelled,
        };
        meta.insert("dead".to_string(), Value::Int(all_dead));
        meta.insert("succeeded".to_string(), Value::Int(all_succeeded));
        meta.insert("cancelled".to_string(), Value::Int(all_cancelled));

        if did_fire_death {
            meta.insert("fired_death".to_string(), Value::Bool(true));
        }
        if did_fire_complete {
            meta.insert("fired_complete".to_string(), Value::Bool(true));
            meta.insert("status".to_string(), Value::String("complete".to_string()));
            meta.insert("completed_at".to_string(), Value::String(timestamp_key()));
        }
        if did_fire_success {
            meta.insert("fired_success".to_string(), Value::Bool(true));
        }

        // Non-closing workers must preserve the existing TTL — writing with None
        // strips any TTL set by the closing worker (race: Worker A slow to write
        // metadata after Worker B already set 24h TTL). Use batch_ttl (30d) for
        // non-closing writes so they never remove a shorter TTL.
        let meta_write_ttl = if did_close {
            Some(24 * 3600i64)
        } else {
            batch_ttl
        };
        if let Err(e) = kv::kv_set(kv_handle, &meta_key, &Value::Map(meta), meta_write_ttl) {
            eprintln!(
                "[ntnt] warning: batch '{}' metadata update failed: {} — batch_status() may show stale data",
                batch_id, e
            );
        }
    }

    if did_close {
        let completion_ttl = 24 * 3600i64;
        for suffix in &["pending", "succeeded", "dead", "cancelled", "total"] {
            let _ = kv::kv_expire(
                kv_handle,
                &format!("{}:{}", counter_prefix, suffix),
                completion_ttl,
            );
        }
        let closed_key = format!("jobs:batch:{}:closed", batch_id);
        let _ = kv::kv_expire(kv_handle, &closed_key, completion_ttl);
    }

    Ok(())
}

/// Returns a zero-padded nanosecond timestamp string for KV key ordering.
/// Format: 20-digit zero-padded Unix timestamp in nanoseconds.
pub fn timestamp_key() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    format!("{:020}", now.as_nanos())
}

// ============================================================================
// Worker helpers
// ============================================================================

/// Calculate retry backoff duration in seconds.
///
/// - "exponential" (default): `base * 2^attempt`, capped at 3600s
/// - "linear": `base * attempt`
/// - "constant": `base`
fn calculate_backoff(strategy: &str, attempt: i64, base_secs: i64) -> i64 {
    match strategy {
        "linear" => base_secs * attempt,
        "constant" => base_secs,
        _ => {
            // "exponential" is the default
            let exp = (2i64).saturating_pow(attempt.max(0) as u32);
            base_secs.saturating_mul(exp).min(3600)
        }
    }
}

/// Create a fully-initialised interpreter for a job worker.
///
/// If a main source file has been recorded via `JOB_RUNTIME.set_source_file()`,
/// reads, parses, and evaluates it in `Worker` execution mode (so that
/// `work_async()`/`work_jobs()` are no-ops during bootstrap), then switches the
/// interpreter to `Job` mode for actual job execution.  This gives the interpreter
/// access to all imports and user-defined functions from the application, so job
/// perform blocks can call any helper the user has defined.
///
/// If no source file has been set (e.g. in unit tests that call `worker_loop`
/// directly) a bare interpreter is returned — job perform bodies run with no
/// application context, which is sufficient for simple test jobs.
///
/// Return replay errors to the pool starter, not just to a detached task.
fn create_job_interpreter() -> Result<crate::interpreter::Interpreter> {
    let Some(source_path) = JOB_RUNTIME.get_source_file() else {
        // No source file set — return a bare interpreter (sufficient for tests).
        // In production this means work_async() was called before any job declarations,
        // so there's nothing useful for the worker to execute anyway.
        eprintln!("[ntnt] warning: worker started without source file — jobs will run without app context");
        return Ok(crate::interpreter::Interpreter::new());
    };

    let failed = |error: &dyn std::fmt::Display| {
        IntentError::runtime_error(format!(
            "job worker initialization failed for '{source_path}': {error}"
        ))
    };
    let source = crate::source::SourceFile::read(&source_path).map_err(|e| failed(&e))?;
    let ast = source.parse().map_err(|e| failed(&e))?;

    let mut interp = crate::interpreter::Interpreter::new();
    // Bootstrap in Worker mode (not Job) so that work_async()/work_jobs()/scale_workers()
    // are no-ops during source evaluation — prevents recursive worker spawning.
    interp.set_execution_mode(crate::interpreter::ExecutionMode::Worker);
    interp.set_current_file(&source_path);
    interp.set_main_source_file(&source_path);
    interp.eval_source(&ast).map_err(|e| failed(&e))?;
    interp.set_execution_mode(crate::interpreter::ExecutionMode::Job);
    Ok(interp)
}

/// Execute a job's perform block using a pre-initialised interpreter.
///
/// Snapshots the interpreter's environment, pushes a child scope for parameters,
/// evaluates the perform body, then unconditionally restores the snapshot.
/// This is depth-independent: even if the perform body has nested blocks that
/// each push their own scope, a panic at any depth restores correctly.
fn execute_in_worker(
    interp: &mut crate::interpreter::Interpreter,
    def: &JobDefinition,
    payload: &HashMap<String, Value>,
) -> std::result::Result<Value, String> {
    // Snapshot before any scope manipulation — unconditional restore is depth-safe
    let snapshot = interp.snapshot_env();

    // Push a child scope for this job's parameters
    interp.push_scope();

    // Inject perform parameters from the payload
    for param in &def.perform_params {
        let val = payload.get(&param.name).cloned().unwrap_or(Value::Unit);
        interp.define_in_scope(param.name.clone(), val);
    }

    // Evaluate the perform body (with contract checking if present)
    let body = def.perform_body.clone();
    let name = def.name.clone();
    let contract = def.perform_contract.clone();
    let previous_probes = std::mem::replace(
        &mut interp.probe_scope,
        super::net::persistent::Scope::new(),
    );
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        interp.eval_block_with_contract(&body, &name, contract.as_ref())
    }));
    // Drop the invocation scope on success, error and caught unwind; preserve
    // worker bootstrap resources and other interpreters' independent owners.
    interp.probe_scope = previous_probes;

    // Unconditionally restore to the snapshot — works regardless of how many
    // nested scopes eval_block leaked on panic.
    interp.restore_env(snapshot);

    // Clean up interpreter state that may have accumulated during a panic.
    // call_depth is incremented on function entry and decremented on exit;
    // a Rust panic skips the decrement, leaving the depth permanently > 0.
    // Reset both deferred statements and call depth together so subsequent
    // jobs on this reused interpreter start from a clean state.
    if result.is_err() {
        interp.clear_deferred();
        interp.reset_call_depth();
        interp.clear_contract_state();
    }

    match result {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(format!("{}", e)),
        Err(panic_info) => {
            let msg = if let Some(s) = panic_info.downcast_ref::<String>() {
                s.clone()
            } else if let Some(s) = panic_info.downcast_ref::<&str>() {
                s.to_string()
            } else {
                "job perform panicked".to_string()
            };
            Err(msg)
        }
    }
}

/// Execute a job's on_failure handler using a pre-initialised interpreter.
///
/// Binds `error` (String) and `attempt` (Int) to the on_failure params
/// (first and second respectively, falling back to those names if the param
/// list is shorter). Ordinary handler errors are best effort. Report a panic
/// so the worker will not automatically repeat the handler's effects.
fn execute_on_failure_in_worker(
    interp: &mut crate::interpreter::Interpreter,
    def: &JobDefinition,
    error: &str,
    attempt: i64,
) -> bool {
    let Some((params, body)) = def.on_failure.as_ref() else {
        return false;
    };

    // Snapshot before scope manipulation — depth-safe restore on panic
    let snapshot = interp.snapshot_env();

    interp.push_scope();

    // Bind by position: first param → error string, second param → attempt int.
    // Also bind the conventional names so handlers can use either.
    interp.define_in_scope("error".to_string(), Value::String(error.to_string()));
    interp.define_in_scope("attempt".to_string(), Value::Int(attempt));

    if let Some(p) = params.first() {
        interp.define_in_scope(p.name.clone(), Value::String(error.to_string()));
    }
    if let Some(p) = params.get(1) {
        interp.define_in_scope(p.name.clone(), Value::Int(attempt));
    }

    let body = body.clone();
    let previous_probes = std::mem::replace(
        &mut interp.probe_scope,
        super::net::persistent::Scope::new(),
    );
    let panic_result =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| interp.eval_block(&body)));
    interp.probe_scope = previous_probes;

    // Unconditionally restore — depth-safe regardless of nested scope leaks
    interp.restore_env(snapshot);

    if panic_result.is_err() {
        interp.clear_deferred();
        interp.reset_call_depth();
        interp.clear_contract_state();
    }
    panic_result.is_err()
}

fn reject_secret_job_payload(payload: &Value) -> Result<()> {
    if payload.contains_secret() {
        return Err(IntentError::type_error(
            "Secret values cannot be captured in job payloads; call require_secret() inside the job"
                .to_string(),
        ));
    }
    crate::stdlib::json::reject_runtime_authority(payload)
}

// KV encodes unsupported values as null. Hashing that fallback could
// identify two different submissions as the same job.
fn valid_unique_payload(value: &Value) -> bool {
    match value {
        Value::Unit | Value::Bool(_) | Value::String(_) | Value::Int(_) => true,
        Value::Float(f) => f.is_finite(),
        Value::Map(m) => m.values().all(valid_unique_payload),
        Value::Array(a) => a.iter().all(valid_unique_payload),
        Value::EnumValue {
            enum_name,
            variant,
            values,
        } => enum_name == "Option" && variant == "None" && values.is_empty(),
        _ => false,
    }
}

impl EnqueueResult {
    fn into_value(self) -> Value {
        match self {
            Self::Created(id) | Self::Captured(id) | Self::Deduplicated(id) => Value::String(id),
        }
    }
}

fn enqueue_result_to_value(result: EnqueueResult) -> Value {
    Value::ok(result.into_value())
}

/// Core implementation shared by `enqueue()`, `enqueue_at()`, and `enqueue_in()`.
///
/// `pending_ts` is the timestamp portion used for the pending key (controls
/// ordering / scheduling).  For immediate jobs pass `timestamp_key()`.  For
/// scheduled jobs pass the future nanosecond timestamp as a 20-digit string.
fn enqueue_internal(
    job_name: &str,
    payload: Value,
    pending_ts: &str,
    scheduled_at: Option<&str>,
    batch_id: Option<&str>,
    override_job_id: Option<&str>,
) -> Result<EnqueueResult> {
    // Look up job in registry
    let job_def = JOB_RUNTIME.get_job(job_name)?;
    let job_def = match job_def {
        Some(def) => def,
        None => {
            return Err(IntentError::runtime_error(format!(
                "Job '{}' is not registered. Define it with: job {} on <queue> {{ perform(...) {{ ... }} }}",
                job_name, job_name
            )));
        }
    };

    enqueue_internal_with_def(
        &job_def,
        job_name,
        payload,
        pending_ts,
        scheduled_at,
        batch_id,
        override_job_id,
    )
}

fn job_priority(job_def: &JobDefinition) -> Result<u8> {
    // Resolve numeric priority from job options
    // Named: critical=5, high=25, normal=50 (default), low=85
    // Numeric: 0-99 inclusive
    Ok(match job_def.options.get("priority") {
        Some(JobOptionValue::String(s)) => match s.as_str() {
            "critical" => 5,
            "high" => 25,
            "normal" => 50,
            "low" => 85,
            other => {
                return Err(IntentError::runtime_error(format!(
                    "Unknown priority '{}'. Use: critical, high, normal, low (or an integer 0-99)",
                    other
                )));
            }
        },
        Some(JobOptionValue::Int(p)) if *p >= 0 && *p <= 99 => *p as u8,
        Some(JobOptionValue::Int(p)) => {
            return Err(IntentError::runtime_error(format!(
                "Priority must be 0-99, got {}",
                p
            )));
        }
        Some(other) => {
            return Err(IntentError::type_error(format!(
                "Priority must be a string (\"critical\", \"high\", \"normal\", \"low\") or integer 0-99, got {:?}",
                other
            )));
        }
        None => 50, // default: "normal"
    })
}

fn job_options(
    job_def: &JobDefinition,
    job_name: &str,
    payload: &Value,
    batch_id: Option<&str>,
) -> Result<(u8, Option<String>, Option<i64>)> {
    reject_secret_job_payload(payload)?;
    job_def.validate_options()?;

    let priority = job_priority(job_def)?;

    // Dedup: if job has `unique` option, compute deterministic hash and check for existing job.
    // Hash determinism: value_to_json_public converts HashMap to serde_json::Map backed by
    // BTreeMap (no `preserve_order` feature), so keys are sorted automatically.
    // Preserve the existing hash so pre-upgrade windows are still visible.
    let unique_secs = match job_def.options.get("unique") {
        Some(JobOptionValue::Int(n)) if *n > 0 => Some(*n),
        _ => None,
    };
    let dedup_key = if unique_secs.is_some() {
        if batch_id.is_none() && !valid_unique_payload(payload) {
            return Err(IntentError::type_error(
                "unique job payload must contain only JSON data; unwrap options and results first",
            ));
        }
        let pjson = serde_json::to_string(&crate::stdlib::kv::value_to_json_public(payload))
            .map_err(|e| {
                IntentError::runtime_error(format!(
                    "Failed to serialize payload for dedup hash: {}",
                    e
                ))
            })?;
        let mut hasher = Sha256::new();
        // Include batch_id in hash so the same job type + payload in different
        // batches gets distinct dedup keys. Without this, seal() could count a
        // job that deduplicates against a different batch's job, leaving the
        // batch stuck with pending > 0 forever.
        let hash_input = match batch_id {
            Some(bid) => format!("{}:{}:{}", job_name, bid, pjson),
            None => format!("{}:{}", job_name, pjson),
        };
        hasher.update(hash_input.as_bytes());
        let full_hash = format!("{:x}", hasher.finalize());
        Some(format!("jobs:unique:{}:{}", job_name, &full_hash[..32]))
    } else {
        None
    };
    Ok((priority, dedup_key, unique_secs))
}

#[allow(clippy::too_many_arguments)]
fn ready_record(
    job_def: &JobDefinition,
    job_name: &str,
    job_id: &str,
    payload: Value,
    priority: u8,
    pending_ts: &str,
    scheduled_at: Option<&str>,
    batch_id: Option<&str>,
    dedup_key: Option<&str>,
) -> (HashMap<String, Value>, String) {
    // Build job data map
    let mut job_data = HashMap::new();
    job_data.insert("id".to_string(), Value::String(job_id.into()));
    job_data.insert("type".to_string(), Value::String(job_name.to_string()));
    job_data.insert("queue".to_string(), Value::String(job_def.queue.clone()));
    job_data.insert("payload".to_string(), payload);
    job_data.insert("status".to_string(), Value::String("pending".to_string()));
    job_data.insert("attempts".to_string(), Value::Int(0));
    job_data.insert("created_at".to_string(), Value::String(timestamp_key()));
    if let Some(bid) = batch_id {
        job_data.insert("batch_id".to_string(), Value::String(bid.to_string()));
    }

    // Copy job options (retry, timeout, etc.)
    for (k, v) in &job_def.options {
        job_data.insert(k.clone(), v.to_value());
    }

    // Add priority and band name to job data
    job_data.insert("priority".to_string(), Value::Int(priority as i64));
    // Derive band name from active band config (if workers are running),
    // falling back to default band ranges when no workers are active yet.
    let band_name = {
        let active = JOB_RUNTIME
            .active_bands
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if active.is_empty() {
            // No workers started yet — use default band ranges
            let defaults = default_bands();
            defaults
                .iter()
                .find(|b| priority >= b.min_priority && priority <= b.max_priority)
                .map(|b| b.name.clone())
                .unwrap_or_else(|| "unknown".to_string())
        } else {
            active
                .iter()
                .find(|b| priority >= b.min_priority && priority <= b.max_priority)
                .map(|b| b.name.clone())
                .unwrap_or_else(|| "unknown".to_string())
        }
    };
    job_data.insert("band".to_string(), Value::String(band_name));

    // Store scheduled_at if provided, and set status to "scheduled" (not "pending")
    // so the CLI can distinguish between ready-to-run and future-dated jobs.
    // The worker claims by scanning jobs:pending:* keys — the status field is for display only.
    if let Some(sat) = scheduled_at {
        job_data.insert("scheduled_at".to_string(), Value::String(sat.to_string()));
        job_data.insert("status".to_string(), Value::String("scheduled".to_string()));
    }

    if let Some(dk) = dedup_key {
        job_data.insert("dedup_key".to_string(), Value::String(dk.into()));
    }

    // Build pending key with priority prefix for band-aware worker claim
    // Format: jobs:pending:<priority_2digit>:<timestamp>:<id>
    let pending_key = format!("jobs:pending:{:02}:{}:{}", priority, pending_ts, job_id);
    job_data.insert(
        "pending_key".to_string(),
        Value::String(pending_key.clone()),
    );
    (job_data, pending_key)
}

fn enqueue_internal_with_def(
    job_def: &JobDefinition,
    job_name: &str,
    payload: Value,
    pending_ts: &str,
    scheduled_at: Option<&str>,
    batch_id: Option<&str>,
    override_job_id: Option<&str>,
) -> Result<EnqueueResult> {
    let (priority, dedup_key, unique_secs) = job_options(job_def, job_name, &payload, batch_id)?;

    let in_test_mode = JOB_RUNTIME
        .test_queue
        .lock()
        .map(|tq| tq.is_some())
        .unwrap_or(false);

    // Keep one candidate ID across guarded admission attempts.
    // Internal callers (e.g., batch callback firing) may pass a deterministic override
    // to keep callback job IDs stable and dedup-safe across retries.
    let job_id = override_job_id
        .map(|s| s.to_string())
        .unwrap_or_else(|| Uuid::new_v4().to_string());

    // Only unversioned batches reserve separately: their counter rollback and
    // dynamic precheck use bare IDs in a batch-specific key space.
    if let (Some(_), Some(dk), false) = (batch_id, &dedup_key, in_test_mode) {
        let kv_handle = JOB_RUNTIME.get_or_init_kv()?;

        // Check for stale dedup key referencing a terminal job.
        if let Ok(Value::String(ref existing_id)) = kv::kv_get(&kv_handle, dk) {
            let data_key = format!("jobs:data:{}", existing_id);
            let is_terminal = match kv::kv_get(&kv_handle, &data_key) {
                Ok(Value::Map(data)) => match data.get("status") {
                    Some(Value::String(s)) => {
                        matches!(s.as_str(), "cancelled" | "dead" | "expired" | "failed")
                    }
                    _ => true,
                },
                Ok(Value::Unit) => false, // data not yet written — treat as live (set_nx arbitrates)
                Ok(_) => false,           // unexpected shape — conservative: treat as live
                Err(_) => {
                    emit_job_event(
                        "job.dedup_warning",
                        &[
                            ("job_id", Value::String(existing_id.clone())),
                            (
                                "reason",
                                Value::String(
                                    "KV error checking existing job status; assuming live"
                                        .to_string(),
                                ),
                            ),
                        ],
                    );
                    false
                }
            };
            if is_terminal {
                kv::conditional::release(&kv_handle, dk, existing_id)?;
            }
        }

        // Atomically claim the dedup slot with our new job_id.
        let ttl = unique_secs;
        let claimed = kv::kv_set_nx(&kv_handle, dk, &Value::String(job_id.clone()), ttl)
            .unwrap_or_else(|e| {
                emit_job_event(
                    "job.dedup_warning",
                    &[(
                        "reason",
                        Value::String(format!("kv_set_nx error (skipping dedup): {}", e)),
                    )],
                );
                true // fail-open: proceed with enqueue on KV error
            });

        if !claimed {
            // Concurrent enqueue already holds the slot — return existing job_id.
            match kv::kv_get(&kv_handle, dk) {
                Ok(Value::String(existing_id)) => {
                    return Ok(EnqueueResult::Deduplicated(existing_id));
                }
                _ => {
                    // Key vanished between set_nx and get (TTL race).
                    // Re-attempt claiming so subsequent enqueues see a live dedup entry.
                    let _ =
                        kv::kv_set_nx(&kv_handle, dk, &Value::String(job_id.clone()), unique_secs);
                }
            }
        }
    }

    // Check test mode
    {
        let mut test_queue = JOB_RUNTIME
            .test_queue
            .lock()
            .map_err(|e| IntentError::runtime_error(format!("Lock error: {}", e)))?;
        if let Some(ref mut queue) = *test_queue {
            let payload_json = serde_json::to_string(&crate::stdlib::kv::value_to_json_public(
                &payload,
            ))
            .map_err(|e| {
                IntentError::runtime_error(format!("Failed to serialize job payload: {}", e))
            })?;
            queue.jobs.push(EnqueuedJob {
                id: job_id.clone(),
                job_type: job_name.to_string(),
                queue: job_def.queue.clone(),
                payload_json,
            });
            return Ok(EnqueueResult::Captured(job_id));
        }
    }

    // Get KV handle (lazy init)
    let kv_handle = JOB_RUNTIME.get_or_init_kv()?;

    let (job_data, _) = ready_record(
        job_def,
        job_name,
        &job_id,
        payload,
        priority,
        pending_ts,
        scheduled_at,
        batch_id,
        dedup_key.as_deref(),
    );

    let data_key = format!("jobs:data:{job_id}");
    let write = history::Prepared::new(&kv_handle, &data_key, None, job_data)?;
    if batch_id.is_none() && override_job_id.is_none() {
        let unique = dedup_key.as_deref().zip(unique_secs);
        if let Some(existing) = write.admit(&kv_handle, &job_id, unique)? {
            return Ok(EnqueueResult::Deduplicated(existing));
        }
    } else if !write.apply(&kv_handle)? {
        return Err(IntentError::runtime_error("job already exists"));
    }

    emit_job_event(
        "job.enqueued",
        &[
            ("job_id", Value::String(job_id.clone())),
            ("type", Value::String(job_name.to_string())),
            ("queue", Value::String(job_def.queue.clone())),
        ],
    );

    Ok(EnqueueResult::Created(job_id))
}

fn persist_job(
    handle: &Value,
    key: &str,
    expected: &mut Option<kv::conditional::Snapshot>,
    data: &HashMap<String, Value>,
    scope: &mut leases::Scope,
) -> bool {
    scope.detach();
    history::worker_write(handle, key, expected, data)
}

fn reenqueue_job(
    kv_handle: &Value,
    expected: &mut Option<kv::conditional::Snapshot>,
    job_data: &HashMap<String, Value>,
    _job_id: &str,
    scope: &mut leases::Scope,
) {
    let ready = leases::ready_data(job_data);
    if let Some(Value::String(id)) = ready.get("id") {
        persist_job(
            kv_handle,
            &format!("jobs:data:{id}"),
            expected,
            &ready,
            scope,
        );
    }
}

/// Retry momentary store contention for a worker operation. `wait` pauses
/// before the next attempt and returns true to give up instead.
fn retry_worker_contention<T>(
    mut wait: impl FnMut() -> bool,
    mut operation: impl FnMut() -> Result<T>,
) -> Result<T> {
    loop {
        match operation() {
            Err(error) if kv::conditional::is_contention_error(&error) && !wait() => {}
            result => return result,
        }
    }
}

const WORKER_CONTENTION_RETRY: std::time::Duration = std::time::Duration::from_millis(25);

/// The concurrency slot an executing attempt holds. Its lease keeps it: a
/// crashed attempt's slot frees once that lease is lost. Dropping the guard
/// frees it at once, because the job body has returned by then.
struct ConcurrencyGuard {
    kv_handle: Value,
    /// Job type, job ID and claim token of the holder.
    slot: Option<(String, String, String)>,
}

impl ConcurrencyGuard {
    /// Free the slot now (e.g., before a long sleep). After this, drop() is a
    /// no-op. A cancelled worker still frees it: its lease can outlive the
    /// attempt. Best effort, for about a second of contention: an entry left
    /// behind stops counting when its lease ends.
    fn release(&mut self) {
        if let Some((job_type, id, token)) = self.slot.take() {
            let mut waits = 0;
            let _ = retry_worker_contention(
                || {
                    waits += 1;
                    if waits > 40 {
                        return true;
                    }
                    std::thread::sleep(WORKER_CONTENTION_RETRY);
                    false
                },
                || kv::job_leases::release_slot(&self.kv_handle, &job_type, &id, &token),
            );
        }
    }
}

impl Drop for ConcurrencyGuard {
    fn drop(&mut self) {
        self.release();
    }
}

/// Worker loop — runs until cooperative cancellation is signalled.
///
/// `kv_info`: serializable KV handle info (reconstructed into a `Value` on entry).
/// `band`: the band configuration (determines floor, ceiling, and poll interval).
/// `queues`: if Some, only process jobs whose queue field matches one of
///           these names; if None, process all queues.
/// Sleep for `dur`; returns `true` if the task was cancelled (caller should `break`).
fn sleep_or_break(dur: std::time::Duration) -> bool {
    #[cfg(test)]
    tests::before_idle();
    sleep_cancellable(dur)
}

/// Re-enqueue a job then sleep for `dur`; returns `true` if cancelled (caller should `break`).
fn reenqueue_and_backoff(
    kv_handle: &Value,
    expected: &mut Option<kv::conditional::Snapshot>,
    job_data: &HashMap<String, Value>,
    job_id: &str,
    dur: std::time::Duration,
    scope: &mut leases::Scope,
) -> bool {
    reenqueue_job(kv_handle, expected, job_data, job_id, scope);
    sleep_cancellable(dur)
}

/// Process-wide rate limit for repetitive worker diagnostics. Contention retries
/// every 25 ms across many slots, so each message kind prints at most once per
/// interval and reports how many repeats it suppressed.
struct LogThrottle {
    next_at: Option<std::time::Instant>,
    suppressed: u64,
}

const WORKER_LOG_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
const WORKER_CONTENTION_VISIBLE_AFTER: std::time::Duration = std::time::Duration::from_secs(2);
static CLAIM_DEFERRED_LOG: Mutex<DeferredLog> = Mutex::new(DeferredLog::new());
// The recovery permit moves between workers. A successful recovery, not a
// successful claim or a change of worker, ends this shared episode.
static RECOVERY_DEFERRED_LOG: Mutex<(DeferredLog, Option<ContentionEpisode>)> =
    Mutex::new((DeferredLog::new(), None));

struct ContentionEpisode {
    since: std::time::Instant,
    retries: u64,
}

/// A busy warning must never suppress the first real storage error.
struct DeferredLog {
    contention: LogThrottle,
    failure: LogThrottle,
}

impl DeferredLog {
    const fn new() -> Self {
        Self {
            contention: LogThrottle::new(),
            failure: LogThrottle::new(),
        }
    }

    fn record(
        &mut self,
        now: std::time::Instant,
        kind: &str,
        band: &str,
        episode: &mut Option<ContentionEpisode>,
        label: Option<&str>,
        error: &IntentError,
    ) -> Option<String> {
        let (mut message, suppressed) = if let Some(label) = label {
            let episode = episode.get_or_insert(ContentionEpisode {
                since: now,
                retries: 0,
            });
            episode.retries = episode.retries.saturating_add(1);
            let elapsed = now.saturating_duration_since(episode.since);
            if elapsed < WORKER_CONTENTION_VISIBLE_AFTER {
                return None;
            }
            let suppressed = self.contention.admit(now, WORKER_LOG_INTERVAL)?;
            let message = format!(
                "[ntnt] job {kind} still deferred after {}ms of contention \
                 (band={band} label={label} retries={}); still retrying",
                elapsed.as_millis(),
                episode.retries
            );
            (message, suppressed)
        } else {
            *episode = None;
            let suppressed = self.failure.admit(now, WORKER_LOG_INTERVAL)?;
            (format!("[ntnt] job {kind} deferred: {error}"), suppressed)
        };
        if suppressed > 0 {
            message.push_str(&format!(" ({suppressed} similar suppressed)"));
        }
        Some(message)
    }
}

impl LogThrottle {
    const fn new() -> Self {
        LogThrottle {
            next_at: None,
            suppressed: 0,
        }
    }

    /// Returns `Some(suppressed_since_last)` when the caller should print.
    fn admit(&mut self, now: std::time::Instant, interval: std::time::Duration) -> Option<u64> {
        if self.next_at.is_some_and(|next_at| now < next_at) {
            self.suppressed = self.suppressed.saturating_add(1);
            return None;
        }
        self.next_at = Some(now + interval);
        Some(std::mem::take(&mut self.suppressed))
    }
}

// Use a generous startup budget, then probe cheaply and occasionally allow a
// longer fallback attempt for higher-latency deployments. Each budget bounds
// the whole connection setup: TCP connect, TLS handshake and setup commands.
const WORKER_CONNECTION_ATTEMPTS: usize = 2;
const WORKER_PRIVATE_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
const WORKER_PRIVATE_STARTUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
const WORKER_PRIVATE_FAST_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(250);
const WORKER_PRIVATE_LONG_RETRY_EVERY: u64 = 6;

fn worker_private_retry_timeout(attempt: u64) -> std::time::Duration {
    if attempt.is_multiple_of(WORKER_PRIVATE_LONG_RETRY_EVERY) {
        WORKER_PRIVATE_STARTUP_TIMEOUT
    } else {
        WORKER_PRIVATE_FAST_TIMEOUT
    }
}

fn retry_worker_resource<T>(
    attempts: usize,
    mut open: impl FnMut() -> Result<T>,
    mut wait_for_retry: impl FnMut(std::time::Duration) -> bool,
) -> Option<T> {
    for attempt in 0..attempts {
        match open() {
            Ok(resource) => return Some(resource),
            Err(error) => {
                eprintln!("[ntnt] worker Redis connection unavailable: {error}");
                if attempt + 1 == attempts || wait_for_retry(std::time::Duration::from_secs(1)) {
                    return None;
                }
            }
        }
    }
    None
}

#[cfg(test)]
fn worker_loop(kv_info: KvHandleInfo, band: BandConfig, queues: Option<Vec<String>>) {
    run_worker(kv_info, band, queues, create_job_interpreter().unwrap());
}

fn run_worker(
    kv_info: KvHandleInfo,
    band: BandConfig,
    queues: Option<Vec<String>>,
    mut interp: crate::interpreter::Interpreter,
) {
    // Redis/Valkey workers own one bounded-lifetime connection per slot. The
    // control-plane handle remains shared, but no worker data-plane traffic is
    // serialized through it.
    let redis_worker = matches!(kv_info.backend.as_str(), "redis" | "valkey");
    let mut owned_kv = if redis_worker {
        retry_worker_resource(
            WORKER_CONNECTION_ATTEMPTS,
            || kv::open_owned_kv(&kv_info.url, WORKER_PRIVATE_STARTUP_TIMEOUT),
            sleep_cancellable,
        )
    } else {
        None
    };
    if redis_worker && owned_kv.is_none() {
        if is_current_task_cancelled() {
            return;
        }
        eprintln!(
            "[ntnt] worker using shared Redis connection after private connection retries exhausted"
        );
    }
    let mut kv_handle = owned_kv
        .as_ref()
        .map_or_else(|| kv_info.to_value(), |owned| owned.value().clone());
    let worker_kv_info = match extract_kv_handle_info(&kv_handle) {
        Ok(info) => info,
        Err(error) => {
            eprintln!("[ntnt] worker KV handle unavailable: {error}");
            return;
        }
    };
    let poll_duration = std::time::Duration::from_millis(band.poll_interval_ms);
    let band_stats = JOB_RUNTIME.get_or_create_band_stats(&band.name);

    let policy = *JOB_RUNTIME
        .lease_policy
        .read()
        .unwrap_or_else(|e| e.into_inner());
    let mut keeper = match leases::Keeper::new(worker_kv_info) {
        Ok(keeper) => keeper,
        Err(error) => {
            eprintln!("[ntnt] {error}");
            return;
        }
    };
    let worker_id = format!("{}:{}", band.name, Uuid::new_v4());
    let mut next_private_retry = std::time::Instant::now() + WORKER_PRIVATE_RETRY_INTERVAL;
    let mut private_retry_attempt = 0_u64;
    // Claim progress is per worker: another slot draining its queue does not
    // mean this slot has acquired the store.
    let mut claim_busy = None;

    loop {
        #[cfg(test)]
        if claim_tests::ACTIVATION.get().is_some() || persistence_tests::finished_attempt() {
            break;
        }
        if is_current_task_cancelled() {
            break;
        }

        if redis_worker && owned_kv.is_none() && std::time::Instant::now() >= next_private_retry {
            private_retry_attempt = private_retry_attempt.saturating_add(1);
            let connect_timeout = worker_private_retry_timeout(private_retry_attempt);
            match kv::open_owned_kv(&kv_info.url, connect_timeout) {
                Ok(candidate) => {
                    let candidate_handle = candidate.value().clone();
                    match extract_kv_handle_info(&candidate_handle).and_then(leases::Keeper::new) {
                        Ok(candidate_keeper) => {
                            keeper = candidate_keeper;
                            kv_handle = candidate_handle;
                            owned_kv = Some(candidate);
                            eprintln!("[ntnt] worker restored private Redis connection");
                        }
                        Err(error) => {
                            eprintln!("[ntnt] worker private Redis retry deferred: {error}");
                        }
                    }
                }
                Err(error) => {
                    eprintln!("[ntnt] worker private Redis retry deferred: {error}");
                }
            }
            next_private_retry = std::time::Instant::now() + WORKER_PRIVATE_RETRY_INTERVAL;
        }

        // Compute floor and ceiling for this band's priority range.
        let floor = band.floor_key();
        let ceiling = band.ceiling_key();

        if let Some(recovery) = JOB_RUNTIME.begin_recovery(std::time::Instant::now()) {
            match kv::job_leases::recover(&kv_handle, 64) {
                Ok(recovered) => {
                    RECOVERY_DEFERRED_LOG
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .1 = None;
                    recovery.finish(std::time::Instant::now(), recovered.more_due);
                    if recovered.requeued + recovered.unknown > 0 {
                        eprintln!(
                            "[ntnt] recovered {} unstarted jobs; {} need reconciliation",
                            recovered.requeued, recovered.unknown
                        );
                    }
                }
                Err(error) => {
                    let label = kv::conditional::contention_label(&error);
                    let now = std::time::Instant::now();
                    let message = {
                        let mut diagnostics = RECOVERY_DEFERRED_LOG
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        let (log, episode) = &mut *diagnostics;
                        log.record(now, "recovery", &band.name, episode, label, &error)
                    };
                    recovery.finish(now, label.is_some());
                    if let Some(message) = message {
                        eprintln!("{message}");
                    }
                }
            }
        }
        let claim = match kv::job_leases::claim_for_queues(
            &kv_handle,
            &floor,
            &ceiling,
            &worker_id,
            policy.duration_ms,
            queues.as_deref(),
        ) {
            Ok(Some(claim)) => {
                claim_busy = None;
                claim
            }
            Ok(None) => {
                claim_busy = None;
                if sleep_or_break(poll_duration.min(std::time::Duration::from_secs(5))) {
                    break;
                }
                continue;
            }
            Err(error) => {
                let label = kv::conditional::contention_label(&error);
                let message = CLAIM_DEFERRED_LOG
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .record(
                        std::time::Instant::now(),
                        "claim",
                        &band.name,
                        &mut claim_busy,
                        label,
                        &error,
                    );
                if let Some(message) = message {
                    eprintln!("{message}");
                }
                let delay = if label.is_some() {
                    std::time::Duration::from_millis(25)
                } else {
                    poll_duration.min(std::time::Duration::from_secs(5))
                };
                if sleep_or_break(delay) {
                    break;
                }
                continue;
            }
        };
        let mut _lease_scope = keeper.attach(&claim, claim.sent, policy);
        let job_id = claim.id;
        let claim_token = claim.token;
        let data_key = format!("jobs:data:{job_id}");
        let mut expected = Some(claim.snapshot);
        let mut job_data = claim.data;

        // Check the primary record too: the clock can move backwards after
        // selection, and older manual retries could carry an earlier queue key.
        if let Some(Value::String(scheduled_at)) = job_data.get("scheduled_at") {
            let now_ts = timestamp_key();
            if scheduled_at.as_str() > now_ts.as_str() {
                emit_job_event(
                    "job.skipped",
                    &[
                        ("job_id", Value::String(job_id.clone())),
                        (
                            "reason",
                            Value::String(format!(
                                "future scheduled_at {} (now {}); deferring execution",
                                scheduled_at, now_ts
                            )),
                        ),
                    ],
                );
                // The prepared write aligns an early key with scheduled_at.
                reenqueue_job(
                    &kv_handle,
                    &mut expected,
                    &job_data,
                    &job_id,
                    &mut _lease_scope,
                );
                if sleep_or_break(poll_duration) {
                    break;
                }
                continue;
            }
        }

        // Expiration check: if job has `expires` option, check if it has exceeded
        // its maximum wait time (time between creation and now). If so, mark as expired
        // and clean up dedup key.
        if let Some(Value::Int(expires_secs)) = job_data.get("expires") {
            let expires_after = *expires_secs;
            if expires_after > 0 {
                let now_nanos = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos();
                match job_data.get("created_at") {
                    Some(Value::String(created_str)) => {
                        match created_str.parse::<u128>() {
                            Ok(created_nanos) => {
                                let age_secs =
                                    (now_nanos.saturating_sub(created_nanos)) / 1_000_000_000;
                                if age_secs >= expires_after as u128 {
                                    // Extract type before mutations
                                    let expired_job_type = match job_data.get("type") {
                                        Some(Value::String(s)) => s.clone(),
                                        _ => String::new(),
                                    };
                                    job_data.insert(
                                        "status".to_string(),
                                        Value::String("expired".to_string()),
                                    );
                                    job_data.insert(
                                        "expired_at".to_string(),
                                        Value::String(timestamp_key()),
                                    );
                                    if !history::worker_write(
                                        &kv_handle,
                                        &data_key,
                                        &mut expected,
                                        &job_data,
                                    ) {
                                        continue;
                                    }
                                    if kv::job_leases::batch::current(&job_data) {
                                        if let Err(e) = update_batch_on_terminal(
                                            &kv_handle, &job_data, &job_id, "expired",
                                        ) {
                                            eprintln!("[ntnt] batch event unavailable: {e}");
                                        }
                                    }
                                    emit_job_event(
                                        "job.expired",
                                        &[
                                            ("job_id", Value::String(job_id.clone())),
                                            ("type", Value::String(expired_job_type)),
                                            ("age_secs", Value::Int(age_secs as i64)),
                                        ],
                                    );
                                    continue;
                                }
                            }
                            Err(_) => {
                                emit_job_event(
                                    "job.expire_warning",
                                    &[
                                        ("job_id", Value::String(job_id.clone())),
                                        (
                                            "error",
                                            Value::String(format!(
                                                "Could not parse created_at '{}' for expiration check",
                                                created_str
                                            )),
                                        ),
                                    ],
                                );
                            }
                        }
                    }
                    _ => {
                        emit_job_event(
                            "job.expire_warning",
                            &[
                                ("job_id", Value::String(job_id.clone())),
                                (
                                    "error",
                                    Value::String(
                                        "Missing created_at field for expiration check".to_string(),
                                    ),
                                ),
                            ],
                        );
                    }
                }
            }
        }

        let job_type = match job_data.get("type") {
            Some(Value::String(s)) => s.clone(),
            _ => continue,
        };

        let def = match JOB_RUNTIME.get_job(&job_type) {
            Ok(Some(d)) => d,
            _ => {
                // A pause can win before this unstarted claim fails. Restore
                // the original job, never the speculative error fields.
                let mut dead = job_data.clone();
                dead.insert("status".into(), Value::String("dead".into()));
                dead.insert(
                    "error".into(),
                    Value::String(format!("No job definition found for '{}'", job_type)),
                );
                dead.insert("dead_at".into(), Value::String(timestamp_key()));
                _lease_scope.detach();
                let result = history::Prepared::new(&kv_handle, &data_key, expected.clone(), dead)
                    .and_then(|write| write.retry(&kv_handle));
                match result {
                    Ok(true) => (),
                    Ok(false) => {
                        reenqueue_job(
                            &kv_handle,
                            &mut expected,
                            &job_data,
                            &job_id,
                            &mut _lease_scope,
                        );
                        continue;
                    }
                    Err(e) => {
                        eprintln!("[ntnt] job '{job_id}': cannot persist missing definition: {e}");
                        continue;
                    }
                }
                if let Err(e) = update_batch_on_terminal(&kv_handle, &job_data, &job_id, "dead") {
                    eprintln!(
                        "[ntnt] warning: batch counter update failed for unknown-type job '{}': {}",
                        job_id, e
                    );
                }
                continue;
            }
        };

        if _lease_scope.cancel.is_cancelled() {
            reenqueue_job(
                &kv_handle,
                &mut expected,
                &job_data,
                &job_id,
                &mut _lease_scope,
            );
            continue;
        }
        // Authorize execution before acquiring non-idempotent limiter slots.
        // A crashed claimed-phase job therefore owns no such resources.
        let before_activation = leases::ready_data(&job_data);
        job_data.insert("status".to_string(), Value::String("active".to_string()));
        job_data.insert("execution_phase".into(), Value::String("executing".into()));
        let active_write =
            match history::Prepared::new(&kv_handle, &data_key, expected.clone(), job_data.clone())
            {
                Ok(write) => write,
                Err(error) => {
                    eprintln!("[ntnt] cannot prepare active state: {error}");
                    break;
                }
            };
        #[cfg(test)]
        claim_tests::before_activation(&_lease_scope);
        let activation = active_write.retry(&kv_handle);
        #[cfg(test)]
        claim_tests::observe_activation(&activation);
        match activation {
            Ok(true) => expected = Some(active_write.next),
            Ok(false) => {
                // A pause may have won between claim and activation. Only
                // return the exact unstarted attempt, never a new owner.
                reenqueue_job(
                    &kv_handle,
                    &mut expected,
                    &job_data,
                    &job_id,
                    &mut _lease_scope,
                );
                continue;
            }
            Err(error) => {
                // A denied claim remains recoverable after its lease expires.
                // Returning it to the same head now would starve unrelated work.
                // Still undo an exact activation whose reply may have been lost.
                let denied = kv::conditional::is_permission_error(&error);
                if denied {
                    eprintln!("[ntnt] job '{job_id}': activation refused: {error}; releasing worker for other jobs");
                }
                let mut restored = false;
                let previous_states = std::iter::once(Some(active_write.next))
                    .chain((!denied).then_some(expected.clone()));
                for previous in previous_states {
                    if let Ok(write) = history::Prepared::new(
                        &kv_handle,
                        &data_key,
                        previous,
                        before_activation.clone(),
                    ) {
                        if matches!(write.apply_owned(&kv_handle), Ok(true)) {
                            restored = true;
                            break;
                        }
                    }
                }
                if !restored && !denied {
                    eprintln!("[ntnt] job '{job_id}': active transition interrupted; indexed lease recovery will classify it");
                }
                continue;
            }
        }

        // Concurrency limit: a slot owned by this attempt's execution lease.
        // Renewal keeps it for as long as the job runs; another worker can
        // count it free only after that lease is lost.
        let mut concurrency_guard = ConcurrencyGuard {
            kv_handle: kv_handle.clone(),
            slot: None,
        };
        if let Some(JobOptionValue::Int(max_slots)) = def.options.get("concurrency") {
            let max = (*max_slots).max(1);
            let limit = usize::try_from(max).unwrap_or(usize::MAX);
            // The attempt's lease token ends this wait if the lease is lost.
            let acquired = retry_worker_contention(
                || sleep_cancellable(WORKER_CONTENTION_RETRY),
                || {
                    kv::job_leases::acquire_slot(
                        &kv_handle,
                        &job_type,
                        &job_id,
                        &claim_token,
                        limit,
                    )
                },
            );
            match acquired {
                Ok(kv::job_leases::Slot::Acquired) => {
                    concurrency_guard.slot =
                        Some((job_type.clone(), job_id.clone(), claim_token.clone()));
                }
                Ok(kv::job_leases::Slot::Full(active)) => {
                    reenqueue_job(
                        &kv_handle,
                        &mut expected,
                        &job_data,
                        &job_id,
                        &mut _lease_scope,
                    );
                    emit_job_event(
                        "job.concurrency_limited",
                        &[
                            ("job_id", Value::String(job_id.clone())),
                            ("type", Value::String(job_type.clone())),
                            ("max", Value::Int(max)),
                            ("current", Value::Int(active as i64)),
                        ],
                    );
                    if sleep_or_break(std::time::Duration::from_millis(500)) {
                        break;
                    }
                    continue;
                }
                // The lease ended before execution. Recovery classifies the
                // attempt; this worker can no longer write it.
                Ok(kv::job_leases::Slot::Lost) => continue,
                // Fail closed: no job of this type runs without a slot, so
                // say why it keeps being requeued.
                Err(error) => {
                    emit_job_event(
                        "job.concurrency_error",
                        &[
                            ("job_id", Value::String(job_id.clone())),
                            ("type", Value::String(job_type.clone())),
                            ("error", Value::String(error.to_string())),
                        ],
                    );
                    if reenqueue_and_backoff(
                        &kv_handle,
                        &mut expected,
                        &job_data,
                        &job_id,
                        std::time::Duration::from_millis(500),
                        &mut _lease_scope,
                    ) {
                        break;
                    }
                    continue;
                }
            }
        }

        // Rate limit: sliding window counter via kv_incr.
        // Uses weighted average of current + previous window to smooth boundary bursts.
        if let Some(JobOptionValue::String(rate_str)) = def.options.get("rate") {
            if let Some(rl) = parse_rate_limit(rate_str) {
                let now_secs = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs() as i64;
                let ws = rl.window_secs as i64;
                let window_start = now_secs - (now_secs % ws);
                let prev_window_start = window_start - ws;
                let rl_key = format!("jobs:ratelimit:{}:{}", job_type, window_start);
                let prev_key = format!("jobs:ratelimit:{}:{}", job_type, prev_window_start);
                match kv::kv_incr(&kv_handle, &rl_key, 1) {
                    Ok(current_count) => {
                        if current_count == 1 {
                            // Best-effort TTL — if it fails, key may leak but counter stays
                            // correct. Deleting would reset the window and allow overage.
                            let _ = kv::kv_expire(&kv_handle, &rl_key, ws * 2);
                        }
                        // Sliding window: weight previous window by how much of it is still relevant
                        let prev_count = match kv::kv_get(&kv_handle, &prev_key) {
                            Ok(Value::Int(n)) => n,
                            Ok(Value::String(s)) => s.parse::<i64>().unwrap_or(0),
                            _ => 0,
                        };
                        let elapsed_pct = (now_secs % ws) as f64 / ws as f64;
                        let weighted =
                            current_count as f64 + prev_count as f64 * (1.0 - elapsed_pct);
                        if weighted > rl.count as f64 {
                            let _ = kv::kv_incr(&kv_handle, &rl_key, -1);
                            concurrency_guard.release();
                            reenqueue_job(
                                &kv_handle,
                                &mut expected,
                                &job_data,
                                &job_id,
                                &mut _lease_scope,
                            );
                            let remaining = ws - (now_secs % ws);
                            emit_job_event(
                                "job.rate_limited",
                                &[
                                    ("job_id", Value::String(job_id.clone())),
                                    ("type", Value::String(job_type.clone())),
                                    ("window", Value::String(rate_str.clone())),
                                    ("current", Value::Int(current_count)),
                                    ("weighted", Value::Float(weighted)),
                                    ("retry_after_secs", Value::Int(remaining)),
                                ],
                            );
                            if sleep_or_break(std::time::Duration::from_secs(
                                remaining.max(1) as u64
                            )) {
                                break;
                            }
                            continue;
                        }
                    }
                    Err(e) => {
                        concurrency_guard.release();
                        emit_job_event(
                            "job.rate_limit_error",
                            &[
                                ("job_id", Value::String(job_id.clone())),
                                ("type", Value::String(job_type.clone())),
                                ("error", Value::String(e.to_string())),
                            ],
                        );
                        if reenqueue_and_backoff(
                            &kv_handle,
                            &mut expected,
                            &job_data,
                            &job_id,
                            poll_duration,
                            &mut _lease_scope,
                        ) {
                            break;
                        }
                        continue;
                    }
                }
            }
        }

        if _lease_scope.cancel.is_cancelled() {
            reenqueue_job(
                &kv_handle,
                &mut expected,
                &job_data,
                &job_id,
                &mut _lease_scope,
            );
            continue;
        }

        // Extract payload map
        let payload = match job_data.get("payload") {
            Some(Value::Map(m)) => m.clone(),
            _ => HashMap::new(),
        };

        // Extract attempt count
        let attempts = match job_data.get("attempts") {
            Some(Value::Int(n)) => *n,
            _ => 0,
        };

        // Emit job.started event
        emit_job_event(
            "job.started",
            &[
                ("job_id", Value::String(job_id.clone())),
                ("type", Value::String(job_type.clone())),
                (
                    "queue",
                    Value::String(
                        job_data
                            .get("queue")
                            .and_then(|v| {
                                if let Value::String(s) = v {
                                    Some(s.clone())
                                } else {
                                    None
                                }
                            })
                            .unwrap_or_default(),
                    ),
                ),
                ("attempt", Value::Int(attempts + 1)),
            ],
        );

        // Track active count for stats
        band_stats
            .active
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        // Record start time for timeout detection and duration stats
        let start = std::time::Instant::now();

        // Set batch context for batch_id() — read batch_id from job_data.
        // Explicitly set None for non-batch jobs to clear any stale value.
        let batch_id_for_context = match job_data.get("batch_id") {
            Some(Value::String(bid)) => Some(bid.clone()),
            _ => None,
        };
        CURRENT_BATCH_ID.with(|c| *c.borrow_mut() = batch_id_for_context);
        let _batch_guard = BatchIdGuard;

        let (exec_result, mut decision) =
            outcome::perform(|| execute_in_worker(&mut interp, &def, &payload));

        let body_elapsed = start.elapsed();
        #[cfg(test)]
        let body_elapsed = persistence_tests::body_elapsed(body_elapsed);
        band_stats
            .active
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        if _lease_scope.cancel.is_cancelled() {
            continue;
        }

        // An explicit timeout is checked after perform returns. Even a late
        // success can have committed effects. Decide before authorizing any
        // handler, retry or terminal accounting; never infer this from text.
        if matches!(job_data.get("timeout"), Some(Value::Int(limit))
            if *limit > 0 && body_elapsed.as_secs() >= *limit as u64)
        {
            decision.reason = Some("job_timeout");
        }

        // A force-stop may already be resolved or cleared. An unreadable
        // record must not authorize another external effect, but the worker
        // can still try persisting its result under the usual commit guards.
        if decision.reason.is_none() {
            if let (Err(error), Some(_)) = (&exec_result, &def.on_failure) {
                let Some(active) = expected.as_ref() else {
                    continue;
                };
                match retry_worker_contention(
                    || sleep_cancellable(WORKER_CONTENTION_RETRY),
                    || {
                        kv::job_leases::authorize_failure_handler(
                            &kv_handle,
                            &job_id,
                            &claim_token,
                            active,
                        )
                    },
                ) {
                    Ok(true) => {
                        if _lease_scope.cancel.is_cancelled() {
                            continue;
                        }
                        decision = outcome::handler(|| {
                            execute_on_failure_in_worker(&mut interp, &def, error, attempts + 1)
                        });
                    }
                    Ok(false) => continue,
                    Err(error) => {
                        eprintln!("[ntnt] job '{job_id}': skipping on_failure; cannot confirm ownership: {error}");
                    }
                }
            } else if let Ok(fresh) = kv::conditional::read(&kv_handle, &data_key) {
                if fresh != expected {
                    continue;
                }
            }
        }

        if _lease_scope.cancel.is_cancelled() {
            continue;
        }
        if let Some(reason) = decision.reason {
            decision.attach(&mut job_data);
            for field in ["status", "execution_phase"] {
                job_data.insert(field.into(), Value::String("outcome_unknown".into()));
            }
            job_data.insert("recovery_reason".into(), Value::String(reason.into()));
            job_data.insert(
                "recovered_at_ms".into(),
                Value::Int(kv::job_leases::millis()),
            );
            // The claim's original deadline need not match the last renewal.
            job_data.remove("lease_expires_at_ms");
            if persist_job(
                &kv_handle,
                &data_key,
                &mut expected,
                &job_data,
                &mut _lease_scope,
            ) {
                emit_job_event(
                    "job.outcome_unknown",
                    &[
                        ("job_id", Value::String(job_id.clone())),
                        ("type", Value::String(job_type.clone())),
                        ("attempt", Value::Int(attempts + 1)),
                        ("reason", Value::String(reason.into())),
                        ("will_retry", Value::Bool(false)),
                    ],
                );
            }
            continue;
        }

        // Record elapsed time for band stats
        let elapsed_ms = start.elapsed().as_millis() as u64;

        // Execute result handling
        match exec_result {
            Ok(_) => {
                // Execution already decremented active; count the completed body., add duration
                band_stats
                    .completed
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                band_stats
                    .total_duration_ms
                    .fetch_add(elapsed_ms, std::sync::atomic::Ordering::Relaxed);

                // Success
                job_data.insert("status".to_string(), Value::String("completed".to_string()));
                job_data.insert("completed_at".to_string(), Value::String(timestamp_key()));
                if !persist_job(
                    &kv_handle,
                    &data_key,
                    &mut expected,
                    &job_data,
                    &mut _lease_scope,
                ) {
                    continue;
                }
                emit_job_event(
                    "job.completed",
                    &[
                        ("job_id", Value::String(job_id.clone())),
                        ("type", Value::String(job_type.clone())),
                    ],
                );
                if let Err(e) =
                    update_batch_on_terminal(&kv_handle, &job_data, &job_id, "succeeded")
                {
                    eprintln!(
                        "[ntnt] warning: batch counter update failed for completed job '{}': {}",
                        job_id, e
                    );
                }
            }
            Err(err_msg) => {
                // Execution already decremented active; count the failed body.
                band_stats
                    .failed
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

                let new_attempts = attempts + 1;

                // Determine retry limit (default 3)
                let retry_limit = match job_data.get("retry") {
                    Some(Value::Int(n)) => *n,
                    _ => 3,
                };

                // Record failed_at on every failure
                let fail_ts = timestamp_key();
                job_data.insert("failed_at".to_string(), Value::String(fail_ts));
                job_data.insert("error".to_string(), Value::String(err_msg.clone()));
                job_data.insert("attempts".to_string(), Value::Int(new_attempts));

                if new_attempts < retry_limit {
                    // Re-enqueue with backoff
                    let backoff_strategy = match job_data.get("backoff") {
                        Some(Value::String(s)) => s.clone(),
                        _ => "exponential".to_string(),
                    };
                    let base_secs = match job_data.get("backoff_base") {
                        Some(Value::Int(n)) => *n,
                        _ => 5,
                    };
                    let delay_secs = calculate_backoff(&backoff_strategy, new_attempts, base_secs);

                    // Build new pending key with future timestamp
                    let future_nanos = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_nanos()
                        + (delay_secs as u128) * 1_000_000_000;
                    let future_ts = format!("{:020}", future_nanos);
                    // Preserve original priority in retry pending key
                    // Priority was validated at enqueue time — default 50 is defensive
                    // for any jobs missing the field (shouldn't happen normally)
                    let job_priority = match job_data.get("priority") {
                        Some(Value::Int(p)) => *p as u8,
                        _ => 50u8,
                    };
                    let new_pending_key =
                        format!("jobs:pending:{:02}:{}:{}", job_priority, future_ts, job_id);

                    // Use "retrying" status so CLI can distinguish retry-waiting
                    // jobs from permanently failed or ready-to-run ones. "retrying"
                    // means the runtime will auto-retry after backoff — clearing these
                    // would be data loss. The pending key in KV still drives worker
                    // claiming — status is for display/filtering only.
                    job_data.insert("status".to_string(), Value::String("retrying".to_string()));
                    job_data.insert(
                        "pending_key".to_string(),
                        Value::String(new_pending_key.clone()),
                    );
                    job_data.insert("scheduled_at".to_string(), Value::String(future_ts.clone()));

                    if !persist_job(
                        &kv_handle,
                        &data_key,
                        &mut expected,
                        &job_data,
                        &mut _lease_scope,
                    ) {
                        continue;
                    }
                    emit_job_event(
                        "job.failed",
                        &[
                            ("job_id", Value::String(job_id.clone())),
                            ("type", Value::String(job_type.clone())),
                            ("error", Value::String(err_msg.clone())),
                            ("attempt", Value::Int(new_attempts)),
                            ("will_retry", Value::Bool(true)),
                        ],
                    );
                } else {
                    // Exhausted retries — mark as dead
                    job_data.insert("status".to_string(), Value::String("dead".to_string()));
                    job_data.insert("dead_at".to_string(), Value::String(timestamp_key()));
                    if !persist_job(
                        &kv_handle,
                        &data_key,
                        &mut expected,
                        &job_data,
                        &mut _lease_scope,
                    ) {
                        continue;
                    }
                    emit_job_event(
                        "job.dead",
                        &[
                            ("job_id", Value::String(job_id.clone())),
                            ("type", Value::String(job_type.clone())),
                            ("error", Value::String(err_msg.clone())),
                            ("attempt", Value::Int(new_attempts)),
                        ],
                    );
                    if let Err(e) = update_batch_on_terminal(&kv_handle, &job_data, &job_id, "dead")
                    {
                        eprintln!(
                            "[ntnt] warning: batch counter update failed for dead job '{}': {}",
                            job_id, e
                        );
                    }
                }
            }
        }
    }
}

// Signal handlers are process-wide. An embedding host may already own shutdown.
static HOST_MANAGES_SHUTDOWN: AtomicBool = AtomicBool::new(false);

/// Tell blocking workers that the host's installed signal handler calls
/// `stdlib::shutdown_runtimes()` and terminates the process on interruption.
/// Call only after installing that handler successfully.
pub fn use_host_shutdown_handler() {
    HOST_MANAGES_SHUTDOWN.store(true, AtomicOrdering::Release);
}

/// Validate control options before opening a queue or starting any workers.
fn control_options(args: &[Value]) -> Result<crate::control_socket::ControlOptions> {
    let get = |key: &str| -> Result<Option<String>> {
        match args.first() {
            Some(Value::Map(opts)) => match opts.get(key) {
                None => Ok(None),
                Some(Value::String(s)) => Ok(Some(s.clone())),
                Some(_) => Err(IntentError::type_error(format!("{key} must be a string"))),
            },
            _ => Ok(None),
        }
    };
    Ok(crate::control_socket::ControlOptions {
        control_socket: get("control_socket")?.map(std::path::PathBuf::from),
        worker_group: get("worker_group")?,
    })
}

/// Parse shared options for work_async() and work_jobs().
///
/// Returns (poll_interval_ms, concurrency, queues).
fn parse_work_opts(args: &[Value]) -> Result<(u64, usize, Option<Vec<String>>)> {
    let mut poll_interval: u64 = 1000;
    let mut concurrency: usize = 1;
    let mut queues: Option<Vec<String>> = None;

    if let Some(opts_val) = args.first() {
        let opts = match opts_val {
            Value::Map(m) => m,
            Value::Unit => return Ok((poll_interval, concurrency, queues)),
            _ => {
                return Err(IntentError::type_error(
                    "work options must be a map".to_string(),
                ))
            }
        };

        if let Some(v) = opts.get("poll_interval") {
            match v {
                Value::Int(n) => poll_interval = (*n).max(1) as u64,
                _ => {
                    return Err(IntentError::type_error(
                        "poll_interval must be an integer (milliseconds)".to_string(),
                    ))
                }
            }
        }

        if let Some(v) = opts.get("concurrency") {
            match v {
                Value::Int(n) => concurrency = (*n).max(1) as usize,
                _ => {
                    return Err(IntentError::type_error(
                        "concurrency must be an integer".to_string(),
                    ))
                }
            }
        }

        if let Some(v) = opts.get("queues") {
            match v {
                Value::Array(arr) => {
                    let mut names = Vec::new();
                    for item in arr {
                        match item {
                            Value::String(s) => names.push(s.clone()),
                            _ => {
                                return Err(IntentError::type_error(
                                    "queues must be an array of strings".to_string(),
                                ))
                            }
                        }
                    }
                    // Repeated names must not crowd other jobs out of the
                    // same-priority contention window.
                    names.sort_unstable();
                    names.dedup();
                    queues = Some(names);
                }
                _ => {
                    return Err(IntentError::type_error(
                        "queues must be an array of strings".to_string(),
                    ))
                }
            }
        }
    }

    Ok((poll_interval, concurrency, queues))
}

/// Parse a single BandConfig from a Value::Map.
///
/// Supports two key styles (design doc API takes precedence):
///   - `"range": [min, max]` **or** `"min_priority"` / `"max_priority"` (legacy)
///   - `"poll": ms` **or** `"poll_interval": ms` (legacy)
///   - `"name"`: required String
///   - `"concurrency"`: optional Int >= 1 (default 1)
///
/// Poll minimum is 100ms; concurrency 0 is rejected, > 32 emits a warning.
fn parse_band_config(m: &HashMap<String, Value>) -> Result<BandConfig> {
    let name = match m.get("name") {
        Some(Value::String(s)) => s.clone(),
        _ => {
            return Err(IntentError::type_error(
                "band config must have a 'name' string".to_string(),
            ))
        }
    };

    // "range": [min, max]  OR  "min_priority" + "max_priority"
    let (min_priority, max_priority): (u8, u8) = if let Some(range_val) = m.get("range") {
        match range_val {
            Value::Array(arr) if arr.len() == 2 => {
                let parse_bound = |v: &Value, label: &str| -> Result<u8> {
                    match v {
                        Value::Int(n) if *n >= 0 && *n <= 99 => Ok(*n as u8),
                        Value::Int(n) => Err(IntentError::runtime_error(format!(
                            "Band \"{}\": {} value {} out of range — priority must be 0-99",
                            name, label, n
                        ))),
                        _ => Err(IntentError::type_error(format!(
                            "Band \"{}\": {} must be an integer 0-99",
                            name, label
                        ))),
                    }
                };
                let min = parse_bound(&arr[0], "range[0]")?;
                let max = parse_bound(&arr[1], "range[1]")?;
                (min, max)
            }
            _ => {
                return Err(IntentError::type_error(format!(
                    "Band \"{}\": \"range\" must be an array [min, max]",
                    name
                )))
            }
        }
    } else {
        // Legacy: separate min_priority / max_priority keys
        let min: u8 = match m.get("min_priority") {
            Some(Value::Int(n)) if *n >= 0 && *n <= 99 => *n as u8,
            Some(Value::Int(n)) => {
                return Err(IntentError::runtime_error(format!(
                    "Band \"{}\": min_priority {} out of range 0-99",
                    name, n
                )))
            }
            _ => {
                return Err(IntentError::type_error(format!(
                    "Band \"{}\": missing \"range\" or \"min_priority\" (integer 0-99)",
                    name
                )))
            }
        };
        let max: u8 = match m.get("max_priority") {
            Some(Value::Int(n)) if *n >= 0 && *n <= 99 => *n as u8,
            Some(Value::Int(n)) => {
                return Err(IntentError::runtime_error(format!(
                    "Band \"{}\": max_priority {} out of range 0-99",
                    name, n
                )))
            }
            _ => {
                return Err(IntentError::type_error(format!(
                    "Band \"{}\": missing \"range\" or \"max_priority\" (integer 0-99)",
                    name
                )))
            }
        };
        (min, max)
    };

    if min_priority > max_priority {
        return Err(IntentError::runtime_error(format!(
            "Band \"{}\" has invalid range [{}, {}] — min must be ≤ max",
            name, min_priority, max_priority
        )));
    }

    let concurrency: usize = match m.get("concurrency") {
        Some(Value::Int(n)) if *n >= 1 => *n as usize,
        Some(Value::Int(n)) if *n == 0 => {
            return Err(IntentError::runtime_error(format!(
                "Band \"{}\" has concurrency 0 — must be at least 1",
                name
            )))
        }
        Some(Value::Int(n)) => {
            return Err(IntentError::runtime_error(format!(
                "Band \"{}\" has negative concurrency ({})",
                name, n
            )))
        }
        None => 1,
        _ => {
            return Err(IntentError::type_error(format!(
                "Band \"{}\": concurrency must be an integer",
                name
            )))
        }
    };

    // "poll": ms  OR  "poll_interval": ms (legacy).  Minimum 100ms.
    let poll_key = if m.contains_key("poll") {
        "poll"
    } else {
        "poll_interval"
    };
    let poll_interval_ms: u64 = match m.get(poll_key) {
        Some(Value::Int(n)) if *n >= 100 => *n as u64,
        Some(Value::Int(n)) if *n > 0 => {
            return Err(IntentError::runtime_error(format!(
                "Band \"{}\" has poll interval {}ms — minimum is 100ms",
                name, n
            )))
        }
        Some(Value::Int(_)) => {
            return Err(IntentError::runtime_error(format!(
                "Band \"{}\" has poll interval 0ms — minimum is 100ms",
                name
            )))
        }
        None => 1000,
        _ => {
            return Err(IntentError::type_error(format!(
                "Band \"{}\": poll interval must be an integer (milliseconds)",
                name
            )))
        }
    };

    Ok(BandConfig {
        name,
        min_priority,
        max_priority,
        concurrency,
        poll_interval_ms,
    })
}

/// Validate a slice of BandConfigs.
///
/// Enforces at startup (fail fast, before any threads spawn):
/// - Non-empty list
/// - No overlapping ranges: `band[N].max < band[N+1].min` for adjacent sorted bands
/// - No gaps: bands must collectively span exactly 0-99
///
/// Concurrency > 32 emits a stderr warning (allowed).
fn validate_bands(bands: &[BandConfig]) -> Result<()> {
    if bands.is_empty() {
        return Err(IntentError::runtime_error(
            "Bands configuration cannot be empty".to_string(),
        ));
    }

    // Warn on unusually high concurrency (allowed, not rejected)
    for band in bands {
        if band.concurrency > 32 {
            let stderr = std::io::stderr();
            let mut locked = stderr.lock();
            let _ = std::io::Write::write_all(
                &mut locked,
                format!(
                    "[WARN] Band \"{}\" has concurrency {} — unusually high \
                     (sleeping threads are cheap, but verify this is intentional)\n",
                    band.name, band.concurrency
                )
                .as_bytes(),
            );
        }
    }

    // Check for duplicate band names
    {
        let mut seen = std::collections::HashSet::new();
        for band in bands {
            if !seen.insert(&band.name) {
                return Err(IntentError::runtime_error(format!(
                    "Duplicate band name \"{}\". Band names must be unique.",
                    band.name
                )));
            }
        }
    }

    // Sort a copy by min_priority to check coverage
    let mut sorted: Vec<&BandConfig> = bands.iter().collect();
    sorted.sort_by_key(|b| b.min_priority);

    // Must start at 0
    if sorted[0].min_priority != 0 {
        return Err(IntentError::runtime_error(format!(
            "Bands must cover the full 0-99 range. Missing: 0-{}.",
            sorted[0].min_priority - 1
        )));
    }

    let mut expected_next: u8 = 0;
    for i in 0..sorted.len() {
        let band = sorted[i];
        if band.min_priority < expected_next {
            // Overlap: find the previous band for a helpful message
            let prev = sorted[i - 1];
            return Err(IntentError::runtime_error(format!(
                "Band ranges overlap — \"{}\" ({}-{}) and \"{}\" ({}-{}) both cover priorities {}-{}",
                prev.name,
                prev.min_priority,
                prev.max_priority,
                band.name,
                band.min_priority,
                band.max_priority,
                band.min_priority,
                prev.max_priority,
            )));
        }
        if band.min_priority > expected_next {
            return Err(IntentError::runtime_error(format!(
                "Priority gap — no band covers priorities {}-{}. \
                 Jobs at these priorities would never be processed.",
                expected_next,
                band.min_priority - 1
            )));
        }
        expected_next = band.max_priority.saturating_add(1);
    }

    // Must end at 99
    if expected_next != 100 {
        return Err(IntentError::runtime_error(format!(
            "Bands must cover the full 0-99 range. Missing: {}-99.",
            expected_next
        )));
    }

    Ok(())
}

/// Parse bands and queues from work opts.
///
/// If `opts["bands"]` is present, parse each element as a BandConfig and
/// validate them. Otherwise, fall back to the legacy path: create a single
/// full-range band from `poll_interval` and `concurrency` opts.
///
/// Returns `(bands, queues)`.
fn parse_bands_and_queues(args: &[Value]) -> Result<(Vec<BandConfig>, Option<Vec<String>>)> {
    let (poll_interval, concurrency, queues) = parse_work_opts(args)?;

    let opts_map = args.first().and_then(|v| match v {
        Value::Map(m) => Some(m),
        _ => None,
    });

    if let Some(m) = opts_map {
        if let Some(bands_val) = m.get("bands") {
            let band_arr = match bands_val {
                Value::Array(arr) => arr,
                _ => {
                    return Err(IntentError::type_error(
                        "'bands' must be an array of band config maps".to_string(),
                    ))
                }
            };

            let mut bands = Vec::with_capacity(band_arr.len());
            for item in band_arr {
                match item {
                    Value::Map(bm) => bands.push(parse_band_config(bm)?),
                    _ => {
                        return Err(IntentError::type_error(
                            "each element of 'bands' must be a map".to_string(),
                        ))
                    }
                }
            }

            validate_bands(&bands)?;
            return Ok((bands, queues));
        }
    }

    // Legacy fallback: single full-range band
    Ok((
        vec![BandConfig {
            name: "normal".to_string(),
            min_priority: 0,
            max_priority: 99,
            concurrency,
            poll_interval_ms: poll_interval,
        }],
        queues,
    ))
}

// Each initialized interpreter stays on its own thread. The pool receives
// only the readiness time and the gate that permits claiming after publication.
type StartupReport =
    std::result::Result<Option<(std::time::Instant, std::sync::mpsc::Sender<()>)>, String>;

fn replay_failure(error: &IntentError) -> StartupReport {
    // Select on the worker, before the error is formatted or queued. A
    // cancellation during later cleanup cannot erase a selected error.
    if is_current_task_cancelled() {
        Ok(None)
    } else {
        Err(error.to_string())
    }
}

/// Spawn a single worker task registered with the ConcurrencyRuntime.
///
/// Returns `(TaskHandle, cancel_arc)` — the `Arc<CancelToken>` is the cooperative
/// cancellation flag for this worker, stored in `JOB_RUNTIME.band_cancel_arcs`
/// so `scale_workers` can cancel excess threads without going through RUNTIME.
fn spawn_worker_task(
    kv_handle: Value,
    band: BandConfig,
    queues: Option<Vec<String>>,
    activation: Option<std::sync::mpsc::Receiver<()>>,
    mut startup: Option<std::sync::mpsc::Sender<StartupReport>>,
) -> Result<(Value, Arc<CancelToken>)> {
    // Extract serializable KvHandleInfo — Value is not Send due to Rc internals.
    let kv_info = extract_kv_handle_info(&kv_handle)?;

    RUNTIME.try_reap_expired_tasks();
    check_task_limit()?;

    let cancelled = Arc::new(CancelToken::new());
    let cancel_clone = Arc::clone(&cancelled);
    let task_id = RUNTIME.register_task(Arc::clone(&cancelled))?;
    RUNTIME.active_tasks.fetch_add(1, AtomicOrdering::Release);
    let start_guard = TaskStartGuard::new(&RUNTIME, task_id);
    // Safe: task_id was just returned by register_task(), so it must be in the registry
    let arcs = RUNTIME
        .get_task_arcs(task_id)?
        .expect("task just registered must exist");

    std::thread::Builder::new()
        .spawn(move || {
            CURRENT_CANCEL_TOKEN.with(|cell| {
                *cell.borrow_mut() = Some(cancelled);
            });
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                // A partial spawn must not evaluate application code.
                if let Some(activation) = activation {
                    if activation.recv().is_err() {
                        return Ok(Value::Unit);
                    }
                }
                if is_current_task_cancelled() {
                    return Ok(Value::Unit);
                }
                RUNTIME.mark_task_started(task_id);
                let interp = match create_job_interpreter() {
                    Ok(interp) => interp,
                    Err(error) => {
                        if let Some(tx) = startup.take() {
                            let _ = tx.send(replay_failure(&error));
                        } else {
                            eprintln!("[ntnt] {error}");
                        }
                        return Err(error);
                    }
                };
                if let Some(tx) = startup.take() {
                    let ready_at = std::time::Instant::now();
                    let (start, published) = std::sync::mpsc::channel();
                    let reported = tx.send(Ok(Some((ready_at, start))));
                    drop(tx);
                    if reported.is_err() || published.recv().is_err() {
                        return Ok(Value::Unit);
                    }
                }
                if !is_current_task_cancelled() {
                    run_worker(kv_info, band, queues, interp);
                }
                Ok(Value::Unit)
            }));
            // A sibling may still be in replay and hold another sender. Report
            // a failed bootstrap directly instead of waiting for disconnection.
            if let Some(tx) = startup {
                let _ = tx.send(if result.is_err() {
                    Err("job worker initialization aborted".into())
                } else {
                    Ok(None)
                });
            }
            finalize_task(task_id, result, &arcs.inner, &arcs.completed_notify);
        })
        .map_err(|e| IntentError::runtime_error(format!("Failed to spawn worker thread: {e}")))?;
    start_guard.commit();

    Ok((Value::TaskHandle(task_id), cancel_clone))
}

// Failed setup drops the start gates and requests cooperative cancellation.
// Never join a worker that may be blocked in application code.
#[derive(Default)]
struct StagedWorkers(Vec<Arc<CancelToken>>);
#[cfg(test)]
thread_local! {
    static CANCEL_IN_CLEANUP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
impl Drop for StagedWorkers {
    fn drop(&mut self) {
        #[cfg(test)]
        if CANCEL_IN_CLEANUP.take() {
            CURRENT_CANCEL_TOKEN.with_borrow(|token| token.as_ref().unwrap().cancel());
        }
        for token in &self.0 {
            token.cancel();
        }
    }
}

// When a pool is replaced, hand its final membership (including scales)
// back to the blocking caller. Async callers retain their task handles only.
type WorkerSet = HashMap<String, Vec<Arc<CancelToken>>>;
pub(crate) type Membership = std::sync::OnceLock<WorkerSet>;
pub(crate) type PoolId = Option<std::sync::Weak<Membership>>;

pub(crate) struct ScaleOrigin<'a> {
    pub(crate) pool: &'a PoolId,
    pub(crate) cancel: &'a AtomicBool,
}

// Mutated with the pool locks, inside the control publication/retirement guard.
static CURRENT_POOL: Mutex<PoolId> = Mutex::new(None);

// Serialized with the local scale commit below. No lifecycle lock is taken
// from a worker-map lock and no backend call runs under this guard.
#[cfg(unix)]
pub(crate) fn revoke_scale_origin(cancel: &AtomicBool) {
    let _authority = CURRENT_POOL.lock().unwrap_or_else(|e| e.into_inner());
    cancel.store(true, AtomicOrdering::Release);
}

fn same_pool(expected: &PoolId, actual: &PoolId) -> bool {
    match (expected, actual) {
        (Some(a), Some(b)) => a.ptr_eq(b),
        (None, None) => true,
        _ => false,
    }
}

pub(crate) fn current_pool() -> PoolId {
    CURRENT_POOL
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

struct StartedPool {
    handles: Vec<Value>,
    displaced: Arc<Membership>,
}

impl StartedPool {
    fn stop(self) {
        // Retirement has the same lock order as publication. The successor
        // either inherits a live listener or starts with a fresh accept queue.
        crate::control_socket::retire_pool(|| {
            let mut ids = JOB_RUNTIME
                .band_worker_task_ids
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut tokens = JOB_RUNTIME
                .band_cancel_arcs
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut bands = JOB_RUNTIME
                .active_bands
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut queues = JOB_RUNTIME
                .active_queues
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut current = CURRENT_POOL.lock().unwrap_or_else(|e| e.into_inner());
            let owns_listener = same_pool(&current, &Some(Arc::downgrade(&self.displaced)));
            let ours = if owns_listener {
                *current = None;
                ids.clear();
                bands.clear();
                *queues = None;
                std::mem::take(&mut *tokens)
            } else {
                self.displaced.get().cloned().unwrap_or_default()
            };
            for token in ours.into_values().flatten() {
                token.cancel();
            }
            owns_listener
        });
    }
}

impl StagedWorkers {
    fn cancelled(&self) -> bool {
        self.0.iter().any(|worker| worker.is_cancelled())
    }
}

fn await_worker(
    reports: &std::sync::mpsc::Receiver<StartupReport>,
    deadline: std::time::Instant,
    interrupted: impl Fn() -> bool,
    staged: &StagedWorkers,
) -> Result<Option<std::sync::mpsc::Sender<()>>> {
    use std::sync::mpsc::RecvTimeoutError;
    use std::time::{Duration, Instant};
    // The caller's task, signal handler and host do not share a channel.
    // Recheck cancellation without renewing the pool's single replay budget.
    const CHECK: Duration = Duration::from_millis(50);
    loop {
        if interrupted() {
            return Ok(None);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        match reports.recv_timeout(remaining.min(CHECK)) {
            // A zero-duration receive can still drain a queued report. Use
            // worker completion time, not the scheduler's delivery time.
            Ok(Ok(Some((at, start)))) if at <= deadline => return Ok(Some(start)),
            Ok(Ok(Some(_))) if interrupted() || staged.cancelled() => return Ok(None),
            Ok(Ok(Some(_))) => {
                return Err(IntentError::runtime_error(format!(
                    "job worker initialization failed: {}",
                    RecvTimeoutError::Timeout
                )))
            }
            Ok(Ok(None)) => return Ok(None),
            Ok(Err(error)) => return Err(IntentError::runtime_error(error)),
            // A direct task-runtime shutdown may cancel only the registered
            // workers. Scan on quiet waits, not once per ready acknowledgement.
            Err(RecvTimeoutError::Timeout) if interrupted() || staged.cancelled() => {
                return Ok(None)
            }
            Err(RecvTimeoutError::Timeout) if remaining > CHECK => continue,
            Err(e) => {
                return Err(IntentError::runtime_error(format!(
                    "job worker initialization failed: {e}"
                )))
            }
        }
    }
}

// None means cancellation won. Once a failure has been selected, a signal
// arriving during cleanup must not convert it to a successful interruption.
fn start_worker_pool(
    kv_handle: Value,
    bands: Vec<BandConfig>,
    queues: Option<Vec<String>>,
    control: crate::control_socket::Startup,
    shutdown: &AtomicBool,
) -> Result<Option<StartedPool>> {
    let interrupted = || {
        control.stopped() || shutdown.load(AtomicOrdering::Acquire) || is_current_task_cancelled()
    };
    let (report, reports) = std::sync::mpsc::channel();
    let mut handles = Vec::new();
    let mut staged = StagedWorkers::default();
    let mut staged_ids = HashMap::new();
    let mut staged_arcs = HashMap::new();
    let mut activations = Vec::new();
    for band in &bands {
        let mut ids = Vec::new();
        let mut arcs = Vec::new();
        for _ in 0..band.concurrency {
            if interrupted() {
                return Ok(None);
            }
            let (activate, activation) = std::sync::mpsc::channel();
            let (handle, cancel_arc) = spawn_worker_task(
                kv_handle.clone(),
                band.clone(),
                queues.clone(),
                Some(activation),
                Some(report.clone()),
            )?;
            if let Value::TaskHandle(id) = &handle {
                ids.push(*id);
            }
            handles.push(handle);
            staged.0.push(Arc::clone(&cancel_arc));
            arcs.push(cancel_arc);
            activations.push(activate);
        }
        staged_ids.insert(band.name.clone(), ids);
        staged_arcs.insert(band.name.clone(), arcs);
    }
    drop(report);
    // Replay can call worker_status(), so hold no pool locks while waiting.
    // As with HTTP startup, use one deadline for all setup acknowledgements.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let cancelled = || interrupted() || staged.cancelled();
    if cancelled() {
        return Ok(None);
    }
    for activate in activations {
        let _ = activate.send(());
    }
    let mut starts = Vec::with_capacity(handles.len());
    for _ in &handles {
        let Some(start) = await_worker(&reports, deadline, interrupted, &staged)? else {
            return Ok(None);
        };
        starts.push(start);
    }

    let publication = match control.publication() {
        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => return Ok(None),
        other => other.map_err(|e| IntentError::runtime_error(e.to_string()))?,
    };
    // Same lock order as scaling. Do not allow a scaler to read an old band or
    // queue filter and subsequently apply it to the newly published task maps.
    let mut task_ids = JOB_RUNTIME
        .band_worker_task_ids
        .lock()
        .map_err(|e| IntentError::runtime_error(format!("Lock error: {}", e)))?;
    let mut cancel_arcs = JOB_RUNTIME
        .band_cancel_arcs
        .lock()
        .map_err(|e| IntentError::runtime_error(format!("Lock error: {}", e)))?;
    let mut active_bands = JOB_RUNTIME
        .active_bands
        .lock()
        .map_err(|e| IntentError::runtime_error(format!("Lock error: {}", e)))?;
    let mut active_queues = JOB_RUNTIME
        .active_queues
        .lock()
        .map_err(|e| IntentError::runtime_error(format!("Lock error: {}", e)))?;

    // Shutdown can win after the last report, including while we waited on
    // a scaler. Validate the acceptor again before replacing any pool maps.
    if cancelled() {
        return Ok(None);
    }
    let displaced = Arc::new(Membership::new());
    let identity = Some(Arc::downgrade(&displaced));
    let publication = publication
        .prepare(identity.clone())
        .map_err(|e| IntentError::runtime_error(e.to_string()))?;
    {
        let mut current = CURRENT_POOL.lock().unwrap_or_else(|e| e.into_inner());
        let old_workers = std::mem::replace(&mut *cancel_arcs, staged_arcs);
        if let Some(previous) = current.as_ref().and_then(std::sync::Weak::upgrade) {
            previous.get_or_init(|| old_workers);
        }
        *current = identity.clone();
    }
    *task_ids = staged_ids;
    *active_bands = bands;
    *active_queues = queues;
    drop(active_queues);
    drop(active_bands);
    drop(cancel_arcs);
    drop(task_ids);

    // Keep the lifecycle guard through the switch of control authority and
    // opening the gates. No socket command holds this guard during dispatch.
    publication.release(|| {
        for start in starts {
            let _ = start.send(());
        }
    });
    staged.0.clear();
    Ok(Some(StartedPool { handles, displaced }))
}

/// Rust entry point shared by the CLI and `work_async`. `None` denotes an
/// interrupted start, not an initialization error or a running pool.
pub fn start_async_workers(args: &[Value], shutdown: &AtomicBool) -> Result<Option<Vec<Value>>> {
    let (bands, queues) = parse_bands_and_queues(args)?;
    let options = control_options(args)?;
    let control = match crate::control_socket::reserve(&options, shutdown) {
        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => return Ok(None),
        other => other.map_err(|e| IntentError::runtime_error(e.to_string()))?,
    };
    let kv_handle = JOB_RUNTIME.get_or_init_kv()?;
    Ok(start_worker_pool(kv_handle, bands, queues, control, shutdown)?.map(|pool| pool.handles))
}

// ============================================================================
// Event emission helper
// ============================================================================

/// Emit a structured job event to stderr as JSON.
fn emit_job_event(event: &str, fields: &[(&str, Value)]) {
    let mut map = HashMap::new();
    map.insert("event".to_string(), Value::String(event.to_string()));
    map.insert("timestamp".to_string(), Value::String(timestamp_key()));
    for (k, v) in fields {
        map.insert(k.to_string(), v.clone());
    }
    // Write JSON to stderr — lock for atomic line output across concurrent workers.
    // serde_json::Map uses BTreeMap (no preserve_order feature), so keys are always
    // alphabetically sorted in the output regardless of HashMap insertion order.
    if let Ok(json) =
        serde_json::to_string(&crate::stdlib::kv::value_to_json_public(&Value::Map(map)))
    {
        let stderr = std::io::stderr();
        let mut locked = stderr.lock();
        let _ = std::io::Write::write_all(&mut locked, format!("{}\n", json).as_bytes());
    }
}

// ============================================================================
// Public API — shared logic for CLI and stdlib bindings
// ============================================================================

/// Result of a retry_job operation
pub enum RetryResult {
    /// Job was re-queued. Contains the queue name.
    Requeued(String),
    /// Job status doesn't allow retry (not retrying/failed/dead).
    NotRetryable(String),
}

/// Result of a cancel_job operation
pub enum CancelResult {
    /// Request applied. A forced active stop (`was_active`) fences the worker
    /// but records `outcome_unknown`, not a terminal cancellation.
    Cancelled { was_active: bool },
    /// Job status doesn't allow cancellation.
    NotCancellable(String),
}

/// Options for listing jobs
pub struct ListJobsOpts {
    pub status: Option<String>,
    pub queue: Option<String>,
    pub limit: usize,
}

/// Options for deleting jobs
pub struct DeleteJobsOpts {
    pub status: String,
    pub older_than_secs: Option<u64>,
}

impl DeleteJobsOpts {
    /// Validate before prompting as well as at the point of deletion.
    pub fn validate(&self) -> Result<()> {
        // Pre-0.4.6 `failed` jobs can still be ready for a worker.
        match self.status.as_str() {
            "completed" | "cancelled" | "dead" | "expired" | "resolved_non_success" => Ok(()),
            _ => Err(IntentError::runtime_error(
                "Can only clear terminal history: completed, cancelled, dead, expired or resolved_non_success",
            )),
        }
    }
}

/// Job status counts for the status summary
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct JobStatusCounts {
    pub pending: u64,
    pub scheduled: u64,
    pub active: u64,
    pub claimed: u64,
    pub outcome_unknown: u64,
    pub resolved_non_success: u64,
    /// Legacy runnable failures, distinct from exhausted (dead) jobs.
    pub failed: u64,
    pub completed: u64,
    pub retrying: u64,
    pub dead: u64,
    pub cancelled: u64,
    pub expired: u64,
    /// Listed records that could not be read, or whose lease could not be
    /// read. Included in `total` only.
    pub unreadable: u64,
    pub total: u64,
}

// Keep the original snapshot for the commit guard. Read-only inspection
// can refresh to a different attempt, which an operator must not act on.
fn operator_job(
    handle: &Value,
    job_id: &str,
) -> Result<(kv::conditional::Snapshot, HashMap<String, Value>)> {
    let key = format!("jobs:data:{job_id}");
    let expected = kv::conditional::read(handle, &key)?
        .ok_or_else(|| IntentError::runtime_error(format!("Job '{job_id}' not found")))?;
    let Value::Map(mut data) = expected.value() else {
        return Err(IntentError::runtime_error(format!(
            "Corrupt job data for '{job_id}'"
        )));
    };
    if matches!(data.get("status"), Some(Value::String(s)) if matches!(s.as_str(), "claimed" | "active"))
    {
        match kv::job_leases::get(handle, job_id)? {
            Some(lease) => {
                data.insert("lease_expires_at_ms".into(), Value::Int(lease.deadline_ms));
            }
            None => {
                data.insert("status".into(), Value::String("outcome_unknown".into()));
            }
        }
    }
    Ok((expected, data))
}

/// Retry a failed/retrying/dead job by ID. Resets attempts, clears errors, re-enqueues.
pub fn retry_job_by_id(job_id: &str) -> Result<RetryResult> {
    let kv_handle = JOB_RUNTIME.get_or_init_kv()?;
    let data_key = format!("jobs:data:{}", job_id);

    let (expected, mut job_data) = operator_job(&kv_handle, job_id)?;
    let status = match job_data.get("status") {
        Some(Value::String(s)) => s.clone(),
        _ => "unknown".to_string(),
    };

    // Accept "failed" for backward compat with pre-v0.4.6 job data
    if status != "retrying" && status != "failed" && status != "dead" {
        return Ok(RetryResult::NotRetryable(status));
    }

    let queue = match job_data.get("queue") {
        Some(Value::String(s)) => s.clone(),
        _ => "default".to_string(),
    };

    let pending_ts = timestamp_key();
    // Priority was validated at enqueue time — default 50 is defensive
    // for any jobs missing the field (shouldn't happen normally)
    let job_priority = match job_data.get("priority") {
        Some(Value::Int(p)) => *p as u8,
        _ => 50u8,
    };
    let new_pending_key = format!("jobs:pending:{:02}:{}:{}", job_priority, pending_ts, job_id);

    let retry_manually = match job_data.get("retry_manually") {
        Some(Value::Int(n)) => n + 1,
        _ => 1,
    };

    job_data.insert("status".to_string(), Value::String("pending".to_string()));
    job_data.insert("attempts".to_string(), Value::Int(0));
    job_data.insert(
        "pending_key".to_string(),
        Value::String(new_pending_key.clone()),
    );
    job_data.insert("retry_manually".to_string(), Value::Int(retry_manually));
    job_data.remove("error");
    job_data.remove("failed_at");
    job_data.remove("dead_at");
    // A dead member is already settled. A manual retry is not a second
    // vote on that batch, even after its closed summary expires.
    if status == "dead" && kv::job_leases::batch::current(&job_data) {
        job_data.remove(kv::job_leases::batch::VERSION);
        job_data.remove("batch_id");
        job_data.remove("dedup_key");
    }

    let write = history::Prepared::new(&kv_handle, &data_key, Some(expected), job_data)?;
    if !write.apply(&kv_handle)? {
        return Err(IntentError::runtime_error(
            "job changed concurrently; inspect before retrying",
        ));
    }

    Ok(RetryResult::Requeued(queue))
}

/// Cancel unstarted work, or fence an active execution with `force`.
/// A force-stop preserves uncertainty, including its reservation and batch debt.
/// Missing leases cannot be treated as evidence that execution never started.
pub fn cancel_job_by_id(job_id: &str, force: bool) -> Result<CancelResult> {
    let kv_handle = JOB_RUNTIME.get_or_init_kv()?;
    let data_key = format!("jobs:data:{}", job_id);

    let (expected, mut job_data) = operator_job(&kv_handle, job_id)?;
    let status = match job_data.get("status") {
        Some(Value::String(s)) => s.clone(),
        _ => "unknown".to_string(),
    };

    let was_active = status == "active";
    match status.as_str() {
        "pending" | "claimed" | "scheduled" | "retrying" | "failed" => {
            job_data.insert("status".into(), Value::String("cancelled".into()));
            job_data.insert("cancelled_at".into(), Value::String(timestamp_key()));
        }
        "active" if force => {
            for field in ["status", "execution_phase"] {
                job_data.insert(field.into(), Value::String("outcome_unknown".into()));
            }
            job_data.insert(
                "recovery_reason".into(),
                Value::String("operator_force_stop".into()),
            );
            job_data.insert("force_stopped_at".into(), Value::String(timestamp_key()));
        }
        _ => return Ok(CancelResult::NotCancellable(status)),
    }
    let write = history::Prepared::new(&kv_handle, &data_key, Some(expected), job_data.clone())?;
    if !write.apply(&kv_handle)? {
        return Err(IntentError::runtime_error(
            "job changed concurrently; inspect before cancelling",
        ));
    }

    if was_active {
        return Ok(CancelResult::Cancelled { was_active });
    }
    if let Err(e) = update_batch_on_terminal(&kv_handle, &job_data, job_id, "cancelled") {
        eprintln!(
            "[ntnt] warning: batch counter update failed for cancelled job '{}': {}",
            job_id, e
        );
    }

    Ok(CancelResult::Cancelled { was_active })
}

/// Enrich a read-only job snapshot with current lease/recovery information.
pub fn inspect_job_data(handle: &Value, data: &mut HashMap<String, Value>) -> Result<()> {
    leases::inspect(handle, data)
}

/// List jobs with optional filters, sorted newest-first.
pub fn list_jobs_filtered(opts: ListJobsOpts) -> Result<Vec<HashMap<String, Value>>> {
    let kv_handle = JOB_RUNTIME.get_or_init_kv()?;
    let data_keys = kv::kv_list(&kv_handle, Some("jobs:data:"))?;

    let mut results = Vec::new();
    for key in &data_keys {
        if let Ok(Value::Map(mut data)) = kv::kv_get(&kv_handle, key) {
            leases::inspect(&kv_handle, &mut data)?;
            if let Some(ref sf) = opts.status {
                match data.get("status") {
                    Some(Value::String(s)) if s == sf.as_str() => {}
                    _ => continue,
                }
            }
            if let Some(ref qf) = opts.queue {
                match data.get("queue") {
                    Some(Value::String(q)) if q == qf.as_str() => {}
                    _ => continue,
                }
            }
            results.push(data);
        }
    }

    // Sort newest-first by created_at
    results.sort_by(|a, b| {
        let ts = |m: &HashMap<String, Value>| -> String {
            match m.get("created_at") {
                Some(Value::String(s)) => s.clone(),
                _ => String::new(),
            }
        };
        ts(b).cmp(&ts(a))
    });
    results.truncate(opts.limit);

    Ok(results)
}

/// Remove matching terminal history, one guarded record at a time. A store
/// error can leave earlier deletions committed. Never follow stored pointers
/// or shorten the independent lifetime of a uniqueness reservation.
pub fn delete_jobs_filtered(opts: DeleteJobsOpts) -> Result<i64> {
    opts.validate()?;
    let handle = JOB_RUNTIME.get_or_init_kv()?;
    let keys = kv::kv_list(&handle, Some("jobs:data:"))?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| IntentError::runtime_error("cannot determine job age"))?
        .as_nanos();
    let mut deleted = 0;
    for key in keys {
        let Some(id) = key.strip_prefix("jobs:data:").filter(|s| !s.is_empty()) else {
            continue;
        };
        let failure = |e: IntentError| {
            IntentError::runtime_error(format!(
                "clearing {key} after {deleted} confirmed deletions: {e}"
            ))
        };
        let Some(snapshot) = kv::conditional::read(&handle, &key).map_err(failure)? else {
            continue;
        };
        let Value::Map(data) = snapshot.value() else {
            continue;
        };
        if !matches!(data.get("status"), Some(Value::String(s)) if s == &opts.status)
            || !matches!(data.get("id"), Some(Value::String(s)) if s == id)
        {
            continue;
        }
        // Older force-cancel writes retained the prior execution phase but
        // changed the status to cancelled, even after a recorded effect.
        if opts.status == "cancelled"
            && data
                .get("execution_phase")
                .is_some_and(|phase| !matches!(phase, Value::String(s) if s == "claimed"))
        {
            continue;
        }
        if let Some(seconds) = opts.older_than_secs {
            let Some(Value::String(created)) = data.get("created_at") else {
                continue;
            };
            let Some(age) = created
                .parse::<u128>()
                .ok()
                .and_then(|ts| now.checked_sub(ts))
            else {
                continue;
            };
            if age < u128::from(seconds) * 1_000_000_000 {
                continue;
            }
        }
        if kv::job_leases::delete_history(&handle, id, &snapshot).map_err(failure)? {
            deleted += 1;
        }
    }
    Ok(deleted)
}

/// Get job status counts across all jobs.
pub fn job_status_counts() -> Result<JobStatusCounts> {
    Ok(job_status_snapshot()?.counts)
}

// ============================================================================
// Batch CLI helpers — called by src/main.rs for `ntnt jobs batches/batch`
// ============================================================================

/// Options for listing batches
pub struct ListBatchesOpts {
    pub status: Option<String>,
    pub limit: usize,
}

/// List batches with optional status filter, sorted newest-first.
pub fn list_batches(opts: ListBatchesOpts) -> Result<Vec<HashMap<String, Value>>> {
    let kv_handle = JOB_RUNTIME.get_or_init_kv()?;
    let meta_keys = kv::kv_list(&kv_handle, Some("jobs:batch:"))?;

    let mut results = Vec::new();
    for key in &meta_keys {
        // Skip counter keys, done-set keys, closed flags, fired flags — only want metadata.
        // Use suffix/infix checks to avoid false positives on batch names.
        if key.contains(":counter:")
            || key.contains(":done:")
            || key.ends_with(":closed")
            || key.contains(":fired:")
        {
            continue;
        }
        if let Ok(Value::Map(mut m)) = kv::kv_get(&kv_handle, key) {
            // Apply status filter.
            if let Some(ref sf) = opts.status {
                match m.get("status") {
                    Some(Value::String(s)) if s == sf.as_str() => {}
                    _ => continue,
                }
            }
            if batch::view(&mut m) {
                results.push(m);
                continue;
            }
            // Legacy batches use separate counter keys.
            let batch_id = match m.get("id") {
                Some(Value::String(s)) => s.clone(),
                _ => continue,
            };
            let cp = format!("jobs:batch:{}:counter", batch_id);
            for counter in &["pending", "succeeded", "dead", "cancelled", "total"] {
                if let Ok(Value::Int(n)) = kv::kv_get(&kv_handle, &format!("{}:{}", cp, counter)) {
                    m.insert(counter.to_string(), Value::Int(n));
                }
            }
            results.push(m);
        }
    }

    // Sort newest-first by created_at.
    results.sort_by(|a, b| {
        let ts = |m: &HashMap<String, Value>| -> String {
            match m.get("created_at") {
                Some(Value::String(s)) => s.clone(),
                _ => String::new(),
            }
        };
        ts(b).cmp(&ts(a))
    });
    results.truncate(opts.limit);

    Ok(results)
}

/// Get full detail for a single batch, including counters and closed/fired flags.
pub fn get_batch_detail(batch_id: &str) -> Result<HashMap<String, Value>> {
    let kv_handle = JOB_RUNTIME.get_or_init_kv()?;
    let meta_key = format!("jobs:batch:{}", batch_id);

    let mut m = match kv::kv_get(&kv_handle, &meta_key)? {
        Value::Map(m) => m,
        _ => {
            return Err(IntentError::runtime_error(format!(
                "Batch '{}' not found — it may have expired or the ID is invalid",
                batch_id
            )));
        }
    };

    if batch::view(&mut m) {
        return Ok(m);
    }
    // Legacy batches use separate counter keys.
    let cp = format!("jobs:batch:{}:counter", batch_id);
    for counter in &["pending", "succeeded", "dead", "cancelled", "total"] {
        if let Ok(Value::Int(n)) = kv::kv_get(&kv_handle, &format!("{}:{}", cp, counter)) {
            m.insert(counter.to_string(), Value::Int(n));
        }
    }

    // Include closed flag.
    let closed_key = format!("jobs:batch:{}:closed", batch_id);
    match kv::kv_get(&kv_handle, &closed_key) {
        Ok(Value::Bool(true)) => {
            m.insert("closed".to_string(), Value::Bool(true));
        }
        _ => {
            m.insert("closed".to_string(), Value::Bool(false));
        }
    }

    // Include fired callback flags.
    let fired_prefix = format!("jobs:batch:{}:fired:", batch_id);
    for cb in &["on_death", "on_complete", "on_success"] {
        let fired_key = format!("{}{}", fired_prefix, cb);
        if let Ok(Value::Bool(true)) = kv::kv_get(&kv_handle, &fired_key) {
            m.insert(
                format!("fired_{}", cb.replace("on_", "")),
                Value::Bool(true),
            );
        }
    }

    Ok(m)
}

/// Get batch detail for the control socket (returns Value for JSON serialization).
pub(crate) fn batch_status_impl(batch_id: &str) -> Result<Value> {
    let m = get_batch_detail(batch_id)?;
    Ok(Value::Map(m))
}

/// List batches for the control socket (returns Value for JSON serialization).
pub(crate) fn list_batches_impl(status: Option<&str>, limit: usize) -> Result<Value> {
    let batches = list_batches(ListBatchesOpts {
        status: status.map(|s| s.to_string()),
        limit,
    })?;
    let list: Vec<Value> = batches.into_iter().map(Value::Map).collect();
    Ok(Value::array(list))
}

// ============================================================================
// Control-socket helpers — called by src/control_socket.rs
// ============================================================================

/// Return a status snapshot of the job worker system.
///
/// Same logic as the `worker_status` NativeFunction; extracted so the control
/// socket can call it directly without going through the stdlib function table.
pub(crate) fn worker_status_impl() -> crate::error::Result<Value> {
    let pending_count = JOB_RUNTIME
        .get_or_init_kv()
        .and_then(|kv| kv::kv_list(&kv, Some("jobs:pending:")))
        .map(|keys| keys.len() as i64)
        .unwrap_or(0);

    let mut result = worker_process_stats();
    if let Ok(kv) = JOB_RUNTIME.get_or_init_kv() {
        refresh_paused_cache(&kv);
    }
    let paused_queue_names: Vec<Value> =
        read_paused_cache().into_iter().map(Value::String).collect();

    result.insert("pending".to_string(), Value::Int(pending_count));
    result.insert(
        "paused_queues".to_string(),
        Value::array(paused_queue_names),
    );
    Ok(Value::Map(result))
}

/// Read only local worker counters, without listing pending keys or
/// refreshing paused queues from a potentially unavailable store.
pub(crate) fn worker_process_stats() -> HashMap<String, Value> {
    // Snapshot related metadata under the same locks used for publication.
    // Release pool locks before taking band_stats to avoid a stats/IDs inversion.
    let (active_bands, task_ids) = {
        let task_ids = JOB_RUNTIME
            .band_worker_task_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let active_bands = JOB_RUNTIME
            .active_bands
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        (active_bands.clone(), task_ids.clone())
    };
    let stats_map_guard = JOB_RUNTIME
        .band_stats
        .read()
        .unwrap_or_else(|e| e.into_inner());

    let mut band_entries = Vec::new();
    for band in &active_bands {
        let mut entry = HashMap::new();
        entry.insert("name".to_string(), Value::String(band.name.clone()));
        entry.insert(
            "min_priority".to_string(),
            Value::Int(band.min_priority as i64),
        );
        entry.insert(
            "max_priority".to_string(),
            Value::Int(band.max_priority as i64),
        );
        entry.insert(
            "concurrency".to_string(),
            Value::Int(band.concurrency as i64),
        );
        entry.insert(
            "poll_interval_ms".to_string(),
            Value::Int(band.poll_interval_ms as i64),
        );

        let worker_count = task_ids
            .get(&band.name)
            .map(|ids| {
                ids.iter()
                    .filter(|id| RUNTIME.task_is_running(**id))
                    .count()
            })
            .unwrap_or(0);
        entry.insert("workers".to_string(), Value::Int(worker_count as i64));

        if let Some(stats) = stats_map_guard.get(&band.name) {
            entry.insert(
                "completed".to_string(),
                Value::Int(stats.completed.load(std::sync::atomic::Ordering::Relaxed) as i64),
            );
            entry.insert(
                "failed".to_string(),
                Value::Int(stats.failed.load(std::sync::atomic::Ordering::Relaxed) as i64),
            );
            entry.insert(
                "active".to_string(),
                Value::Int(stats.active.load(std::sync::atomic::Ordering::Relaxed) as i64),
            );
            let total_ms = stats
                .total_duration_ms
                .load(std::sync::atomic::Ordering::Relaxed);
            let completed = stats.completed.load(std::sync::atomic::Ordering::Relaxed);
            let avg_ms = total_ms.checked_div(completed).unwrap_or(0);
            entry.insert("avg_duration_ms".to_string(), Value::Int(avg_ms as i64));
        } else {
            entry.insert("completed".to_string(), Value::Int(0));
            entry.insert("failed".to_string(), Value::Int(0));
            entry.insert("active".to_string(), Value::Int(0));
            entry.insert("avg_duration_ms".to_string(), Value::Int(0));
        }

        band_entries.push(Value::Map(entry));
    }

    let mut result = HashMap::new();
    result.insert("bands".to_string(), Value::array(band_entries));
    result.insert(
        "redis_transaction_conflicts".to_string(),
        Value::Int(kv::conditional::redis_transaction_conflicts().min(i64::MAX as u64) as i64),
    );
    result
}

/// Scale the number of worker threads for a named band up or down.
///
/// Same logic as the `scale_workers` NativeFunction; extracted so the control
/// socket can call it directly without going through the stdlib function table.
pub(crate) fn scale_workers_impl(
    band_name: &str,
    target_count: usize,
) -> crate::error::Result<Value> {
    scale_workers_for_pool(band_name, target_count, None)
}

pub(crate) fn scale_workers_for_pool(
    band_name: &str,
    target_count: usize,
    accepted: Option<ScaleOrigin<'_>>,
) -> Result<Value> {
    scale_workers_with_spawn_and_liveness(
        band_name,
        target_count,
        |kv, band, queues, gate| spawn_worker_task(kv, band, queues, gate, None),
        |id| RUNTIME.task_is_running(id),
        accepted,
    )
}

fn prune_finished_workers(
    ids: &mut Vec<u64>,
    arcs: &mut Vec<Arc<CancelToken>>,
    is_running: &mut impl FnMut(u64) -> bool,
) {
    debug_assert_eq!(ids.len(), arcs.len());
    let workers: Vec<_> = ids.drain(..).zip(arcs.drain(..)).collect();
    for (id, arc) in workers {
        if is_running(id) {
            ids.push(id);
            arcs.push(arc);
        }
    }
}

fn scale_workers_with_spawn_and_liveness(
    band_name: &str,
    target_count: usize,
    mut spawn: impl FnMut(
        Value,
        BandConfig,
        Option<Vec<String>>,
        Option<std::sync::mpsc::Receiver<()>>,
    ) -> Result<(Value, Arc<CancelToken>)>,
    mut is_running: impl FnMut(u64) -> bool,
    accepted: Option<ScaleOrigin<'_>>,
) -> Result<Value> {
    let kv_handle = JOB_RUNTIME.get_or_init_kv()?;
    // Hold the publication locks from configuration lookup through map update.
    let mut task_ids_map = JOB_RUNTIME
        .band_worker_task_ids
        .lock()
        .map_err(|e| IntentError::runtime_error(format!("Lock error: {}", e)))?;
    let mut cancel_map = JOB_RUNTIME
        .band_cancel_arcs
        .lock()
        .map_err(|e| IntentError::runtime_error(format!("Lock error: {}", e)))?;
    let mut active = JOB_RUNTIME
        .active_bands
        .lock()
        .map_err(|e| IntentError::runtime_error(format!("Lock error: {}", e)))?;
    let queues = JOB_RUNTIME
        .active_queues
        .lock()
        .map_err(|e| IntentError::runtime_error(format!("Lock error: {}", e)))?;
    if accepted
        .as_ref()
        .is_some_and(|origin| !same_pool(origin.pool, &current_pool()))
    {
        return Err(IntentError::runtime_error(
            "worker pool changed before scaling",
        ));
    }
    // The endpoint can stop while the same async pool is still current.
    // Do not acquire the lifecycle lock here: publication takes it first.
    let check_endpoint = || {
        if accepted
            .as_ref()
            .is_some_and(|origin| origin.cancel.load(AtomicOrdering::Acquire))
        {
            return Err(IntentError::runtime_error(
                "worker control endpoint stopped",
            ));
        }
        Ok(())
    };
    check_endpoint()?;
    let band_config = active
        .iter()
        .find(|b| b.name == band_name)
        .cloned()
        .ok_or_else(|| {
            IntentError::runtime_error(format!(
                "scale_workers(): band '{}' not found. Call work_async() or work_jobs() first.",
                band_name
            ))
        })?;

    let ids = task_ids_map.entry(band_name.to_string()).or_default();
    let arcs = cancel_map.entry(band_name.to_string()).or_default();
    prune_finished_workers(ids, arcs, &mut is_running);
    check_endpoint()?;
    let current_count = arcs.len();
    let mut activations = Vec::new();
    let mut staged_ids = Vec::new();
    let mut staged_arcs = Vec::new();
    if target_count > current_count {
        // Reuse pool startup's activation protocol: no worker may bootstrap or
        // claim a job before the entire scale-up has succeeded. On error all
        // senders drop, and already-staged threads exit without doing any work.
        for _ in current_count..target_count {
            let (activate, activation) = std::sync::mpsc::channel();
            let (handle, cancel_arc) = spawn(
                kv_handle.clone(),
                band_config.clone(),
                queues.clone(),
                Some(activation),
            )?;
            // Shutdown closes the endpoint before sweeping registered tasks.
            // If that sweep could have missed this registration, drop every
            // activation sender instead of publishing the staged workers.
            check_endpoint()?;
            let Value::TaskHandle(id) = handle else {
                return Err(IntentError::runtime_error(
                    "spawn_worker_task returned unexpected value type",
                ));
            };
            staged_ids.push(id);
            staged_arcs.push(cancel_arc);
            activations.push(activate);
        }
    }
    // A listener-only replacement does not change the pool ID. Linearize
    // endpoint revocation against the small map-update and gate-open step,
    // not against registration, storage, or the worker's application code.
    let authority = accepted
        .as_ref()
        .map(|_| CURRENT_POOL.lock().unwrap_or_else(|e| e.into_inner()));
    check_endpoint()?;
    if target_count < current_count {
        for arc in arcs.drain(target_count..) {
            arc.cancel();
        }
        ids.drain(target_count..ids.len());
    } else {
        ids.extend(staged_ids);
        arcs.extend(staged_arcs);
    }

    // Publish count, IDs and cancellation handles before allowing any new worker
    // to enter app code. Lock order matches start_worker_pool and status readers.
    if let Some(band) = active.iter_mut().find(|b| b.name == band_name) {
        band.concurrency = target_count;
    }
    drop(queues);
    drop(active);
    drop(cancel_map);
    drop(task_ids_map);
    for activate in activations {
        let _ = activate.send(());
    }
    drop(authority);
    Ok(Value::ok(Value::Unit))
}

fn set_queue_paused(queue_name: &str, paused: bool) -> crate::error::Result<Value> {
    let kv_handle = JOB_RUNTIME.get_or_init_kv()?;
    if paused {
        let now_ts = now_nanos_str();
        kv::kv_set(
            &kv_handle,
            &format!("jobs:paused:{}", queue_name),
            &Value::String(now_ts.clone()),
            None,
        )?;
        JOB_RUNTIME
            .paused_queues
            .write()
            .map_err(|e| IntentError::runtime_error(format!("Lock error: {}", e)))?
            .insert(queue_name.to_string());
        emit_job_event(
            "queue.paused",
            &[
                ("queue", Value::String(queue_name.to_string())),
                ("paused_at", Value::String(now_ts)),
            ],
        );
    } else {
        kv::kv_del(&kv_handle, &format!("jobs:paused:{}", queue_name))?;
        JOB_RUNTIME
            .paused_queues
            .write()
            .map_err(|e| IntentError::runtime_error(format!("Lock error: {}", e)))?
            .remove(queue_name);
        emit_job_event(
            "queue.resumed",
            &[("queue", Value::String(queue_name.to_string()))],
        );
    }
    Ok(Value::ok(Value::Unit))
}

pub(crate) fn pause_queue_impl(queue_name: &str) -> crate::error::Result<Value> {
    set_queue_paused(queue_name, true)
}

pub(crate) fn resume_queue_impl(queue_name: &str) -> crate::error::Result<Value> {
    set_queue_paused(queue_name, false)
}

fn refresh_paused_cache(kv_handle: &Value) {
    if let Ok(keys) = kv::kv_list(kv_handle, Some("jobs:paused:")) {
        let refreshed = keys
            .iter()
            .filter_map(|k| k.strip_prefix("jobs:paused:"))
            .map(str::to_string)
            .collect();
        if let Ok(mut paused) = JOB_RUNTIME.paused_queues.write() {
            *paused = refreshed;
        }
    }
}

/// Read the cached paused queue names (sorted).
fn read_paused_cache() -> Vec<String> {
    JOB_RUNTIME
        .paused_queues
        .read()
        .map(|p| {
            let mut names: Vec<String> = p.iter().cloned().collect();
            names.sort();
            names
        })
        .unwrap_or_default()
}

/// Return nanosecond epoch as a string (used for paused_at timestamp).
fn now_nanos_str() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        .to_string()
}

// ============================================================================
// Module Export
// ============================================================================

pub fn init() -> HashMap<String, Value> {
    let mut module = HashMap::new();

    // @ntnt configure_queue
    // @module std/jobs
    // @module_description Background job queue with persistent storage
    // @signature configure_queue(opts: Map) -> Result<Unit, String>
    // Configure job storage and terminal-history TTLs for this process.
    // Default store: "sqlite:./jobs.db". Completed/cancelled records expire
    // 30 days after finishing; dead/failed/expired/resolved_non_success after 90 days.
    // Optional retention map: enabled (boolean), completed_days, failed_days
    // and resolution_days. Resolution receipts expire independently after
    // 90 days by default even when ordinary retention is disabled. Day counts
    // must be integers 1..365000. Omitting retention uses defaults. Use the same
    // configuration in every writer. Settings affect subsequent state writes,
    // not existing TTLs or legacy history without TTL. Live jobs have no TTL.
    // Redis expires keys natively; SQLite physically sweeps expired KV rows in
    // bounded batches while the store is open. No count/byte eviction limits.
    // Durable execution leases default to 300 seconds, renewed every 30 seconds.
    // Advanced lease_seconds accepts integers 10..86400; renewal uses one-third
    // of the duration capped at 30 seconds. Configure before starting workers.
    // Expired unstarted claims recover automatically; authorized executions
    // become outcome_unknown with no TTL or automatic replay. A positive job
    // timeout is checked after perform returns, not an interrupt. Reaching it
    // also leaves the attempt unknown, without on_failure. Interrupted public
    // Redis/Valkey operations can also block retries (see job_reconciliation).
    // A concurrency slot lasts as long as its lease, so a crashed worker's slot
    // frees when that lease expires. Upgrade workers together; old active
    // or claimed jobs without leases are shown as outcome_unknown.
    // Keep queue changes out of top-level setup: worker, job CLI and hot reload
    // replay reject pause_queue, resume_queue, cancel_job, retry_job, resolve_job and delete_jobs.
    // Use a configuration-only file for inspection, not a script with side effects.
    // A Redis/Valkey store uses the std/kv open() URL rules: redis:// and
    // valkey:// are plaintext; rediss:// and valkeys:// use TLS verified against
    // the host CA store (chain and host name), with no plaintext fallback.
    // @param opts Map with optional store, retention, lease_seconds and testing-mode options
    // @returns Result indicating success or error
    // @example configure_queue(map { "store": "sqlite:./jobs.db" }) ~ "Use SQLite for job storage"
    // @example configure_queue(map { "store": "redis://localhost:6379" }) ~ "Use Redis for job storage"
    // @example configure_queue(map { "store": "rediss://cache.example.com:6380" }) ~ "Use Redis over verified TLS"
    module.insert(
        "configure_queue".to_string(),
        Value::NativeFunction {
            name: "configure_queue".to_string(),
            arity: 1,
            max_arity: 1,
            requires: None,
            func: |args| {
                if args.len() != 1 {
                    return Err(IntentError::type_error(
                        "configure_queue() requires 1 argument (opts)".to_string(),
                    ));
                }

                let opts = match &args[0] {
                    Value::Map(m) => m,
                    _ => {
                        return Err(IntentError::type_error(
                            "configure_queue() requires a map argument".to_string(),
                        ))
                    }
                };

                let retention = HistoryRetention::parse(opts.get("retention"))?;
                let lease_policy = leases::Policy::parse(opts.get("lease_seconds"))?;

                // Check for testing mode
                if let Some(Value::String(mode)) = opts.get("mode") {
                    if mode == "testing" {
                        if reconciliation::in_cli() {
                            return Err(IntentError::runtime_error("Reconciliation requires a persistent queue, not testing mode"));
                        }
                        let mut tq = JOB_RUNTIME.test_queue.lock().map_err(|e| {
                            IntentError::runtime_error(format!("Lock error: {}", e))
                        })?;
                        *tq = Some(TestQueue::default());
                        return Ok(Value::ok(Value::Unit));
                    }
                }

                // Extract store URL
                let store_url = match opts.get("store") {
                    Some(Value::String(s)) => s.clone(),
                    Some(_) => {
                        return Err(IntentError::type_error(
                            "configure_queue() 'store' option must be a string".to_string(),
                        ))
                    }
                    None => DEFAULT_STORE.to_string(),
                };

                // Validate URL format — redis/valkey need explicit scheme,
                // everything else is treated as a SQLite path (consistent with std/kv).
                // The URL is not echoed: it may hold a password.
                if store_url.contains("://") && !crate::stdlib::redis_tls::is_redis_url(&store_url)
                {
                    return Err(IntentError::runtime_error(
                        "Invalid store URL. Use a file path for SQLite, or redis://, rediss:// (TLS), valkey:// or valkeys:// (TLS) for Redis/Valkey",
                    ));
                }

                if let Some(reader) = reconciliation::cli_reader(Some(&store_url)) {
                    reader?;
                    return Ok(Value::ok(Value::Unit));
                }

                // Worker bootstrap re-evaluates configuration. Reuse the same
                // store instead of registering another connection per worker.
                let mut info = JOB_RUNTIME.kv_handle_info.lock()
                    .map_err(|e| IntentError::runtime_error(format!("Lock error: {}", e)))?;
                let next = match info.as_ref() {
                    Some(h) if h.url == store_url => h.clone(),
                    _ => {
                        let handle = kv::open_kv(&store_url)?;
                        kv::job_leases::require_supported_server(&handle)?;
                        extract_kv_handle_info(&handle)?
                    }
                };
                *JOB_RUNTIME.kv_url.lock()
                    .map_err(|e| IntentError::runtime_error(format!("Lock error: {}", e)))? = store_url;
                *JOB_RUNTIME.history_retention.write()
                    .map_err(|e| IntentError::runtime_error(format!("Lock error: {}", e)))? = retention;
                *JOB_RUNTIME.lease_policy.write().map_err(|_| IntentError::runtime_error("lease configuration lock poisoned"))? = lease_policy;
                *info = Some(next);

                Ok(Value::ok(Value::Unit))
            },
        },
    );

    // @ntnt enqueue
    // @module std/jobs
    // @signature enqueue(job_name: String, args: Map) -> Result<String, String>
    // @signature enqueue(batch_handle: Map, job_name: String, args: Map) -> Result<Unit, String>
    // Enqueue a background job for processing, or buffer a job into an open batch.
    //
    // Two-arg form on persistent queues: commit the job, ready entry and
    // optional uniqueness reservation together. A duplicate returns the original
    // ID without extending its window, even after completed history expires.
    // Use positive integer seconds for unique and JSON data for its payload.
    // On unconfirmed admission inspect the job and its effects before retrying.
    // A persistent parent failing after an unconfirmed publication preserves
    // the candidate ID for job_reconciliation instead of automatically retrying.
    // Testing mode captures each call with a fresh ID and no uniqueness reservation.
    // Three-arg form buffers up to 256 JSON maps (1 MiB of JSON in total)
    // in memory, returning Ok(Unit), not a job ID. Seal also checks the
    // size of the encoded records before publishing anything.
    // @param job_name The registered job name (e.g., "SendEmail") — 2-arg form
    // @param args A map of arguments to pass to the job's perform block
    // @param batch_handle The batch handle returned by batch() — 3-arg form (first positional)
    // @returns 2-arg: Result<String, String> containing the job ID; 3-arg: Result<Unit, String>
    // @gotcha The typechecker cannot distinguish the 2-arg and 3-arg overloads at compile time. Passing enqueue("name", string, map) will typecheck but fail at runtime. This is a known gap — the runtime validates argument types strictly.
    // @example enqueue("SendEmail", map { "to": "alice@example.com" }) ~ "Enqueue an email job"
    // @example enqueue(b, "ProcessRow", map { "row_id": row_id }) ~ "Buffer job into a batch"
    module.insert(
        "enqueue".to_string(),
        Value::NativeFunction {
            name: "enqueue".to_string(),
            arity: 2,
            max_arity: 3,
            requires: Some(crate::interpreter::RuntimeCapability::JobEnqueue),
            func: |args| {
                match args.len() {
                    2 => {
                        // Normal enqueue: (job_name, args)
                        let job_name = match &args[0] {
                            Value::String(s) => s.clone(),
                            _ => {
                                return Err(IntentError::type_error(
                                    "enqueue() first argument must be a string job name".to_string(),
                                ))
                            }
                        };
                        let payload = match &args[1] {
                            Value::Map(_) => args[1].clone(),
                            _ => {
                                return Err(IntentError::type_error(
                                    "enqueue() second argument must be a map".to_string(),
                                ))
                            }
                        };
                        enqueue_internal(&job_name, payload, &timestamp_key(), None, None, None)
                            .map(enqueue_result_to_value)
                    }
                    3 => {
                        // Batch enqueue: (batch_handle, job_name, args)
                        let batch_id = match &args[0] {
                            Value::Map(m) => match m.get("_batch_id") {
                                Some(Value::String(bid)) => bid.clone(),
                                _ => {
                                    return Err(IntentError::type_error(
                                        "enqueue() first argument must be a batch handle (map with _batch_id)".to_string(),
                                    ))
                                }
                            },
                            _ => {
                                return Err(IntentError::type_error(
                                    "enqueue() with 3 arguments requires a batch handle as first argument".to_string(),
                                ))
                            }
                        };
                        let job_name = match &args[1] {
                            Value::String(s) => s.clone(),
                            _ => {
                                return Err(IntentError::type_error(
                                    "enqueue() second argument must be a string job name".to_string(),
                                ))
                            }
                        };
                        let payload = match &args[2] {
                            Value::Map(_) => args[2].clone(),
                            _ => {
                                return Err(IntentError::type_error(
                                    "enqueue() third argument must be a map".to_string(),
                                ))
                            }
                        };
                        reject_secret_job_payload(&payload)?;
                        // Validate before JSON conversion can turn two different
                        // buffered inputs into the same null-valued payload.
                        if !valid_unique_payload(&payload) {
                            return Err(IntentError::type_error("tracked batch payload must contain only JSON data"));
                        }
                        let payload_json = serde_json::to_string(
                            &kv::value_to_json_public(&payload),
                        )
                        .map_err(|e| {
                            IntentError::runtime_error(format!(
                                "Failed to serialize batch payload: {}",
                                e
                            ))
                        })?;
                        // Validate job type is registered before buffering
                        if JOB_RUNTIME.get_job(&job_name)?.is_none() {
                            return Err(IntentError::runtime_error(format!(
                                "Unknown job type '{}' — make sure it is defined with a job block before enqueueing",
                                job_name
                            )));
                        }
                        let mut batches = BATCH_RUNTIME.batches.lock().map_err(|e| {
                            IntentError::runtime_error(format!("Batch lock error: {}", e))
                        })?;
                        match batches.get_mut(&batch_id) {
                            Some(batch) if batch.status == BatchStatus::Sealing => {
                                Err(IntentError::runtime_error(format!(
                                    "Batch '{}' is being sealed — no more enqueues accepted",
                                    batch_id
                                )))
                            }
                            Some(batch) => {
                                let used = batch.buffered.iter().map(|j| j.payload_json.len()).sum::<usize>();
                                if batch.buffered.len() >= kv::job_leases::batch::MAX_MEMBERS
                                    || used.saturating_add(payload_json.len()) > kv::job_leases::batch::MAX_BYTES {
                                    return Err(batch::too_large());
                                }
                                batch.buffered.push(BufferedJob { job_type: job_name, payload_json });
                                // Return Unit — the job has no KV identity until seal()
                                Ok(Value::ok(Value::Unit))
                            }
                            None => Err(IntentError::runtime_error(format!(
                                "Batch '{}' not found (may have been sealed or pruned after 1h of inactivity)",
                                batch_id
                            ))),
                        }
                    }
                    _ => Err(IntentError::type_error(
                        "enqueue() requires 2-3 arguments: (job_name, args) or (batch, job_name, args)".to_string(),
                    )),
                }
            },
        },
    );

    // @ntnt resolve_job
    // @module std/jobs
    // @signature resolve_job(job_id: String, decision: Map) -> Result<Map, String>
    // Record a verified outcome for one unchanged uncertain attempt. Never replay it.
    //
    // Use the exact observation_id from job_reconciliation. Require independent
    // confirmation of success or non_success. A timeout alone proves neither.
    // An identical decision returns the original retained receipt, even after
    // clearing job history. A conflicting decision fails. The caller supplies
    // actor; authenticate and authorize it separately. Never include secrets.
    // @param job_id ID of the unresolved job
    // @param decision String fields observation_id, outcome, actor, reason and optional evidence_ref
    // @returns Ok(Map) with the retained decision and receipt metadata
    // @error Err ~ "Invalid, stale, conflicting or unconfirmed decision" fix: "Read job_resolution before repeating the identical request"
    // @example resolve_job(id, decision) ~ "Confirm the inspected outcome without retrying"
    // @example resolve_job(id, map { "observation_id": observed, "outcome": "success", "actor": actor, "reason": "Delivery verified" }) ~ "Record verified success"
    // @see_also job_reconciliation, job_resolution
    module.insert(
        "resolve_job".into(),
        Value::NativeFunction {
            name: "resolve_job".into(),
            arity: 2,
            max_arity: 2,
            requires: Some(RuntimeCapability::JobEnqueue),
            func: resolution::decide,
        },
    );

    // @ntnt job_resolution
    // @module std/jobs
    // @signature job_resolution(job_id: String) -> Result<Map, String>
    // Read the retained decision for one resolved job, independently of job history.
    //
    // Restrict access to the actor, reason and evidence reference. An absent
    // receipt is not evidence of an unresolved job or permission to replay it.
    // @param job_id The original job ID
    // @returns Ok(Map) with decision_id, resolved_at_ms and the recorded decision
    // @error Err ~ "Missing, expired or unreadable receipt" fix: "Inspect the job and external system; never infer success"
    // @example job_resolution(id) ~ "Check the retained receipt"
    // @example job_resolution("abc-123") ~ "Look up a prior decision by job ID"
    // @see_also resolve_job, job_reconciliation
    module.insert(
        "job_resolution".into(),
        Value::NativeFunction {
            name: "job_resolution".into(),
            arity: 1,
            max_arity: 1,
            requires: None,
            func: resolution::lookup,
        },
    );

    // @ntnt jobs_status
    // @module std/jobs
    // @signature jobs_status() -> Result<Map, String>
    // Read aggregate status of the shared job store, not worker-process counters.
    //
    // Same schema as ntnt jobs status --json. Check complete and each metric's
    // quality before interpreting a count. An incomplete zero is unknown, not
    // an empty queue. Walks all job records; this is not an atomic queue snapshot.
    // @returns Ok(Map) with schema_version, scope, sampled_at_ms, complete, counts, due and recovery
    // @error Err ~ "Queue unavailable or testing mode" fix: "Check the configured persistent store and read permissions"
    // @example jobs_status() ~ "Read shared queue status once"
    // @example unwrap(jobs_status())["due"]["now"] ~ "Inspect the due count and its quality"
    // @see_also job_reconciliation, job_status, queue_status, worker_status
    module.insert(
        "jobs_status".into(),
        Value::NativeFunction {
            name: "jobs_status".into(),
            arity: 0,
            max_arity: 0,
            requires: None,
            func: status::native,
        },
    );

    // @ntnt job_reconciliation
    // @module std/jobs
    // @signature job_reconciliation(opts?: Map) -> Result<Map, String>
    // Inspect one page of unresolved jobs or a single unresolved attempt.
    //
    // Read only. Uses the configured queue or an existing default store, not test capture.
    // job_timeout means perform reached its configured limit. Public Redis/Valkey
    // reasons distinguish kv_setup_timeout, kv_reply_lost and kv_cleanup_interrupted
    // (primary confirmed). The on_failure_ prefix identifies the handler;
    // on_failure_panic means the handler panicked. unknown_since_ms records
    // when uncertainty was observed, not when the external effect occurred.
    // child_admissions, when present, lists unconfirmed candidate_id or batch_id
    // and partial bulk results (failed_index, created_ids). A final truncated
    // record means incomplete evidence. Check the children independently.
    // Inspect reason and next_action. For supported cases, pass observation_id (not
    // attempt_id) to resolve_job only after independently verifying external effects.
    // No payload, raw error or claim token. Follow next_cursor until null even on
    // empty pages. Nonzero unreadable means the result is incomplete. No replay.
    // @param opts Optional string fields: job_id or cursor, and an exact queue filter
    // @returns Ok(Map) with schema_version, sampled_at_ms, items, unreadable and next_cursor
    // @error Err ~ "Invalid options, unavailable storage or an unmatched/unreadable ID" fix: "Check the query and store; do not infer an outcome from an error"
    // @example job_reconciliation() ~ "Start a reconciliation scan"
    // @example job_reconciliation(map { "queue": "mail" }) ~ "Inspect unresolved mail jobs"
    // @see_also resolve_job, job_resolution, job_status, list_jobs
    module.insert(
        "job_reconciliation".to_string(),
        Value::NativeFunction {
            name: "job_reconciliation".to_string(),
            arity: 0,
            max_arity: 1,
            requires: None,
            func: reconciliation::native,
        },
    );

    // @ntnt job_status
    // @module std/jobs
    // @signature job_status(job_id: String) -> Result<Map, String>
    // Get the current status and data for a job by its ID.
    //
    // Returns the full job data map including status, type, queue, payload,
    // attempts, and timestamps. Claimed/active records include worker_id,
    // claim_token, execution_phase and lease_expires_at_ms. Expired executing
    // leases become outcome_unknown, never automatically retried or expired as
    // history. Worker-recorded uncertainty includes recovery_reason (such as
    // job_timeout or kv_reply_lost) and recovered_at_ms. Check the reason and
    // verify the effects of both perform and any failure handler before resolving.
    // Inspect child_admissions for failed child publications when present.
    // Legacy active records without leases are shown as outcome_unknown.
    // A resolved attempt has resolved_at_ms and status completed or
    // resolved_non_success. Its audit receipt is separate (job_resolution).
    // Returns an error if the job ID is not found.
    // @param job_id The job ID returned by enqueue()
    // @returns Result containing the job data map or an error
    // @example job_status("abc-123") ~ "Check job status"
    module.insert(
        "job_status".to_string(),
        Value::NativeFunction {
            name: "job_status".to_string(),
            arity: 1,
            max_arity: 1,
            requires: None,
            func: |args| {
                if args.len() != 1 {
                    return Err(IntentError::type_error(
                        "job_status() requires 1 argument (job_id)".to_string(),
                    ));
                }

                let job_id = match &args[0] {
                    Value::String(s) => s.clone(),
                    _ => {
                        return Err(IntentError::type_error(
                            "job_status() requires a string job ID".to_string(),
                        ))
                    }
                };

                let kv_handle = JOB_RUNTIME.get_or_init_kv()?;
                let data_key = format!("jobs:data:{}", job_id);
                let result = kv::kv_get(&kv_handle, &data_key)?;

                match result {
                    Value::Unit => Err(IntentError::runtime_error(format!(
                        "Job '{}' not found",
                        job_id
                    ))),
                    Value::Map(mut data) => {
                        leases::inspect(&kv_handle, &mut data)?;
                        Ok(Value::ok(Value::Map(data)))
                    }
                    other => Ok(Value::ok(other)),
                }
            },
        },
    );

    // @ntnt cancel_job
    // @module std/jobs
    // @module_description Background job queue with persistent storage
    // @signature cancel_job(job_id: String, opts?: Map) -> Result<Bool, String>
    // Cancel a job by its ID.
    //
    // Cancel pending, scheduled, retrying, legacy failed or still-owned claimed work.
    // For active work, force removes the matching lease and records outcome_unknown.
    // It cannot undo an external effect. The job keeps its uniqueness window, has no
    // history TTL and does not settle its batch. A missing lease on claimed or active
    // work also means outcome_unknown; even force cannot cancel an unknown outcome.
    // @param job_id The job ID returned by enqueue()
    // @param opts Optional map. Pass `map { "force": true }` to fence active work.
    // @returns Ok(true) if cancelled or fenced, Ok(false) otherwise. Check job_status after force: true does not mean terminal cancellation.
    // @example cancel_job("abc-123") ~ "Cancel a pending job"
    // @example cancel_job("abc-123", map { "force": true }) ~ "Fence an active job for reconciliation"
    // @see_also retry_job, job_status
    module.insert(
        "cancel_job".to_string(),
        Value::NativeFunction {
            name: "cancel_job".to_string(),
            arity: 1,
            max_arity: 2,
            requires: Some(RuntimeCapability::JobEnqueue),
            func: |args| {
                if args.is_empty() || args.len() > 2 {
                    return Err(IntentError::type_error(
                        "cancel_job() requires 1-2 arguments (job_id, opts?)".to_string(),
                    ));
                }
                let job_id = match &args[0] {
                    Value::String(s) => s.clone(),
                    _ => {
                        return Err(IntentError::type_error(
                            "cancel_job() first argument must be a string job ID".to_string(),
                        ))
                    }
                };
                let force = if args.len() > 1 {
                    match &args[1] {
                        Value::Map(opts) => matches!(opts.get("force"), Some(Value::Bool(true))),
                        _ => false,
                    }
                } else {
                    false
                };
                match cancel_job_by_id(&job_id, force)? {
                    CancelResult::Cancelled { .. } => Ok(Value::ok(Value::Bool(true))),
                    CancelResult::NotCancellable(_) => Ok(Value::ok(Value::Bool(false))),
                }
            },
        },
    );

    // @ntnt enqueue_at
    // @module std/jobs
    // @signature enqueue_at(job_name: String, timestamp: Int, args: Map) -> Result<String, String>
    // Enqueue a job to run at a specific future time.
    //
    // The timestamp is a Unix nanosecond timestamp (Int). The job will not be
    // picked up by workers until the current time reaches that timestamp.
    // @param job_name The registered job name (e.g., "SendEmail")
    // @param timestamp Unix nanosecond timestamp when the job should run
    // @param args A map of arguments to pass to the job's perform block
    // @returns Result containing the job ID string or an error
    // @example enqueue_at("SendEmail", now_nanos + 3600_000_000_000, map { "to": "alice@example.com" }) ~ "Enqueue email in 1 hour"
    // @see_also enqueue_in, enqueue
    module.insert(
        "enqueue_at".to_string(),
        Value::NativeFunction {
            name: "enqueue_at".to_string(),
            arity: 3,
            max_arity: 3,
            requires: Some(crate::interpreter::RuntimeCapability::JobEnqueue),
            func: |args| {
                if args.len() != 3 {
                    return Err(IntentError::type_error(
                        "enqueue_at() requires 3 arguments (job_name, timestamp, args)".to_string(),
                    ));
                }

                let job_name = match &args[0] {
                    Value::String(s) => s.clone(),
                    _ => {
                        return Err(IntentError::type_error(
                            "enqueue_at() first argument must be a string job name".to_string(),
                        ))
                    }
                };

                let ts_nanos =
                    match &args[1] {
                        Value::Int(n) => *n,
                        _ => return Err(IntentError::type_error(
                            "enqueue_at() second argument must be an integer nanosecond timestamp"
                                .to_string(),
                        )),
                    };

                if ts_nanos < 0 {
                    return Err(IntentError::runtime_error(
                        "enqueue_at() timestamp must be non-negative".to_string(),
                    ));
                }

                let payload = match &args[2] {
                    Value::Map(_) => args[2].clone(),
                    _ => {
                        return Err(IntentError::type_error(
                            "enqueue_at() third argument must be a map".to_string(),
                        ))
                    }
                };

                let pending_ts = format!("{:020}", ts_nanos);
                enqueue_internal(
                    &job_name,
                    payload,
                    &pending_ts,
                    Some(&pending_ts),
                    None,
                    None,
                )
                .map(enqueue_result_to_value)
            },
        },
    );

    // @ntnt enqueue_in
    // @module std/jobs
    // @signature enqueue_in(job_name: String, delay_secs: Int, args: Map) -> Result<String, String>
    // Enqueue a job to run after a delay in seconds.
    //
    // Calculates the future timestamp as `now + delay_secs` and enqueues the job
    // to run no earlier than that time. Convenience wrapper around enqueue_at().
    // @param job_name The registered job name (e.g., "SendEmail")
    // @param delay_secs Number of seconds to wait before the job becomes eligible
    // @param args A map of arguments to pass to the job's perform block
    // @returns Result containing the job ID string or an error
    // @example enqueue_in("SendEmail", 3600, map { "to": "alice@example.com" }) ~ "Send email in 1 hour"
    // @example enqueue_in("PurgeCache", 300, map {}) ~ "Purge cache in 5 minutes"
    // @see_also enqueue_at, enqueue
    module.insert(
        "enqueue_in".to_string(),
        Value::NativeFunction {
            name: "enqueue_in".to_string(),
            arity: 3,
            max_arity: 3,
            requires: Some(crate::interpreter::RuntimeCapability::JobEnqueue),
            func: |args| {
                if args.len() != 3 {
                    return Err(IntentError::type_error(
                        "enqueue_in() requires 3 arguments (job_name, delay_secs, args)"
                            .to_string(),
                    ));
                }

                let job_name = match &args[0] {
                    Value::String(s) => s.clone(),
                    _ => {
                        return Err(IntentError::type_error(
                            "enqueue_in() first argument must be a string job name".to_string(),
                        ))
                    }
                };

                let delay_secs = match &args[1] {
                    Value::Int(n) => *n,
                    _ => {
                        return Err(IntentError::type_error(
                            "enqueue_in() second argument must be an integer (seconds)".to_string(),
                        ))
                    }
                };

                let payload = match &args[2] {
                    Value::Map(_) => args[2].clone(),
                    _ => {
                        return Err(IntentError::type_error(
                            "enqueue_in() third argument must be a map".to_string(),
                        ))
                    }
                };

                let future_nanos = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
                    + (delay_secs.max(0) as u128) * 1_000_000_000;
                let pending_ts = format!("{:020}", future_nanos);
                enqueue_internal(
                    &job_name,
                    payload,
                    &pending_ts,
                    Some(&pending_ts),
                    None,
                    None,
                )
                .map(enqueue_result_to_value)
            },
        },
    );

    // @ntnt work_async
    // @module std/jobs
    // @signature work_async(opts?: Map) -> Array<TaskHandle>
    // Start one or more background worker threads that process jobs from the queue.
    //
    // On success returns an Array of TaskHandles (even for a single worker) that
    // can be used with cancel_task() to stop the workers. Workers run until
    // cancelled. If configure_queue() hasn't been called, auto-initializes
    // with the default SQLite store.
    // @param opts Optional configuration map:
    //   - "poll_interval": poll interval in milliseconds (default 1000)
    //   - "concurrency": number of parallel worker threads (default 1)
    //   - "queues": only claim matching queues; omit for all, [] for none
    // Control options: "control_socket" and "worker_group" override NTNT_CONTROL_SOCKET
    // and NTNT_WORKER_GROUP. Paths resolve from the source project; see docs/worker-control.md.
    // The initial pool must finish source replay within 10 seconds before any
    // worker can claim a job. Cancellation during startup raises an error and
    // discards the staged pool, as do ownership and replay failures.
    // @returns Array of TaskHandles (one per worker)
    // @see_also work_jobs, cancel_task
    // @example work_async() ~ "Start a single background worker"
    // @example work_async(map { "concurrency": 4, "poll_interval": 500 }) ~ "Start 4 workers polling every 500ms"
    // @example work_async(map { "queues": ["emails", "payments"] }) ~ "Process only specific queues"
    module.insert(
        "work_async".to_string(),
        Value::NativeFunction {
            name: "work_async".to_string(),
            arity: 0,
            max_arity: 1,
            requires: Some(RuntimeCapability::JobWorkers),
            func: |args| {
                start_async_workers(args, &AtomicBool::new(false))?
                    .map(Value::array)
                    .ok_or_else(|| IntentError::runtime_error("job worker startup cancelled"))
            },
        },
    );

    // @ntnt work_jobs
    // @module std/jobs
    // @signature work_jobs(opts?: Map) -> Unit
    // Run a blocking worker loop that processes jobs from the queue.
    //
    // Runs on the current thread until interrupted (Ctrl-C) or cancelled via
    // cooperative cancellation. Typically called at the end of a worker script.
    // If configure_queue() hasn't been called, auto-initializes with the
    // default SQLite store.
    // The initial pool must finish source replay within 10 seconds. A replay
    // failure raises a startup error rather than waiting with no workers.
    // Cancelling the calling task during setup abandons the pool and returns
    // Unit. A worker still loading application code cannot claim a job later.
    // @param opts Optional configuration map:
    //   - "poll_interval": poll interval in milliseconds (default 1000)
    //   - "queues": only claim matching queues; omit for all, [] for none
    //   - "control_socket": Unix endpoint path (env: NTNT_CONTROL_SOCKET)
    //   - "worker_group": stable group name (env: NTNT_WORKER_GROUP; default "default")
    // @returns Unit (blocks until cancelled)
    // @see_also work_async, enqueue
    // @example work_jobs() ~ "Run a blocking worker (at end of worker script)"
    // @example work_jobs(map { "poll_interval": 500 }) ~ "Poll every 500ms"
    module.insert(
        "work_jobs".to_string(),
        Value::NativeFunction {
            name: "work_jobs".to_string(),
            arity: 0,
            max_arity: 1,
            requires: Some(RuntimeCapability::JobWorkers),
            func: |args| {
                let (bands, queues) = parse_bands_and_queues(args)?;
                let options = control_options(args)?;
                let control = match crate::control_socket::start_control_socket(&options) {
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                        return Ok(Value::Unit)
                    }
                    other => other.map_err(|e| IntentError::runtime_error(e.to_string()))?,
                };
                let kv_handle = JOB_RUNTIME.get_or_init_kv()?;

                // Set up Ctrl-C handler — sets a shared shutdown flag
                let shutdown = Arc::new(AtomicBool::new(false));
                let shutdown_clone = Arc::clone(&shutdown);
                if !HOST_MANAGES_SHUTDOWN.load(AtomicOrdering::Acquire) {
                    ctrlc::set_handler(move || {
                        shutdown_clone.store(true, AtomicOrdering::Release);
                    })
                    .map_err(|e| {
                        IntentError::runtime_error(format!("Failed to set Ctrl-C handler: {}", e))
                    })?;
                }

                let Some(pool) = start_worker_pool(kv_handle, bands, queues, control, &shutdown)?
                else {
                    return Ok(Value::Unit);
                };
                while !shutdown.load(AtomicOrdering::Acquire) && !is_current_task_cancelled() {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                pool.stop();
                std::thread::sleep(std::time::Duration::from_millis(500));
                Ok(Value::Unit)
            },
        },
    );

    // @ntnt scale_workers
    // @module std/jobs
    // @signature scale_workers(band_name: String, count: Int) -> Result<Unit, String>
    // Scale the number of worker threads for a named band up or down.
    //
    // Adds workers (up to count) or cancels excess workers cooperatively.
    // Only takes effect after work_async() has been called to initialise
    // the band pool. Returns Err if the band name is not found.
    // @param band_name The band to scale (e.g. "critical", "high", "normal", "low")
    // @param count Target number of concurrent workers for this band (>= 1)
    // @returns Ok(Unit) on success, Err(String) if band not found or count < 1
    // @see_also work_async, worker_status
    // @example scale_workers("critical", 8) ~ "Scale critical band to 8 workers"
    // @example scale_workers("normal", 1) ~ "Scale normal band down to 1 worker"
    module.insert(
        "scale_workers".to_string(),
        Value::NativeFunction {
            name: "scale_workers".to_string(),
            arity: 2,
            max_arity: 2,
            requires: Some(RuntimeCapability::JobWorkers),
            func: |args| {
                let band_name = match args.first() {
                    Some(Value::String(s)) => s.clone(),
                    _ => {
                        return Err(IntentError::type_error(
                            "scale_workers() requires a band name string".to_string(),
                        ))
                    }
                };
                let target_count: usize = match args.get(1) {
                    Some(Value::Int(n)) if *n >= 1 && (*n as u64) <= usize::MAX as u64 => {
                        *n as usize
                    }
                    Some(Value::Int(n)) if *n < 1 => {
                        return Err(IntentError::runtime_error(format!(
                            "scale_workers() count must be >= 1, got {}",
                            n
                        )))
                    }
                    Some(Value::Int(n)) => {
                        return Err(IntentError::runtime_error(format!(
                            "scale_workers() count {} exceeds platform maximum",
                            n
                        )))
                    }
                    _ => {
                        return Err(IntentError::type_error(
                            "scale_workers() requires an integer count".to_string(),
                        ))
                    }
                };

                scale_workers_impl(&band_name, target_count)?;
                Ok(Value::ok(Value::Unit))
            },
        },
    );

    // @ntnt worker_status
    // @module std/jobs
    // @signature worker_status() -> Map
    // Return a status snapshot of the job worker system.
    //
    // Returns a map with per-band stats and a system-wide pending count.
    // Requires work_async() to have been called to populate band data.
    // @returns Map with keys: "bands" (Array of per-band stat maps), "pending" (Int total pending jobs)
    // @see_also work_async, scale_workers
    // @example worker_status() ~ "Get current worker and queue stats"
    module.insert(
        "worker_status".to_string(),
        Value::NativeFunction {
            name: "worker_status".to_string(),
            arity: 0,
            max_arity: 0,
            requires: None,
            func: |_args| worker_status_impl(),
        },
    );

    // @ntnt pause_queue
    // @module std/jobs
    // @signature pause_queue(queue: String) -> Result<Unit, String>
    // Pause a queue before new executions. Already authorized jobs can finish.
    // Due jobs can still age-expire while paused, without running their bodies.
    // @example pause_queue("emails") ~ "Stop processing the emails queue"
    module.insert(
        "pause_queue".to_string(),
        Value::NativeFunction {
            name: "pause_queue".to_string(),
            arity: 1,
            max_arity: 1,
            requires: Some(RuntimeCapability::JobEnqueue),
            func: |args| {
                if args.len() != 1 {
                    return Err(IntentError::type_error(
                        "pause_queue() requires 1 argument (queue)".to_string(),
                    ));
                }
                let queue = match &args[0] {
                    Value::String(s) => s.clone(),
                    _ => {
                        return Err(IntentError::type_error(
                            "pause_queue() requires a string queue name".to_string(),
                        ))
                    }
                };
                pause_queue_impl(&queue)
            },
        },
    );

    // @ntnt resume_queue
    // @module std/jobs
    // @signature resume_queue(queue: String) -> Result<Unit, String>
    // Resume a queue — its jobs are eligible at the next matching poll.
    // @example resume_queue("emails") ~ "Resume processing the emails queue"
    module.insert(
        "resume_queue".to_string(),
        Value::NativeFunction {
            name: "resume_queue".to_string(),
            arity: 1,
            max_arity: 1,
            requires: Some(RuntimeCapability::JobEnqueue),
            func: |args| {
                if args.len() != 1 {
                    return Err(IntentError::type_error(
                        "resume_queue() requires 1 argument (queue)".to_string(),
                    ));
                }
                let queue = match &args[0] {
                    Value::String(s) => s.clone(),
                    _ => {
                        return Err(IntentError::type_error(
                            "resume_queue() requires a string queue name".to_string(),
                        ))
                    }
                };
                resume_queue_impl(&queue)
            },
        },
    );

    // @ntnt queue_status
    // @module std/jobs
    // @signature queue_status(queue: String) -> Map
    // Get the current status of a queue, including whether it is paused.
    // @example queue_status("emails") ~ "Check if emails queue is paused"
    module.insert(
        "queue_status".to_string(),
        Value::NativeFunction {
            name: "queue_status".to_string(),
            arity: 1,
            max_arity: 1,
            requires: None,
            func: |args| {
                if args.len() != 1 {
                    return Err(IntentError::type_error(
                        "queue_status() requires 1 argument (queue)".to_string(),
                    ));
                }
                let queue = match &args[0] {
                    Value::String(s) => s.clone(),
                    _ => {
                        return Err(IntentError::type_error(
                            "queue_status() requires a string queue name".to_string(),
                        ))
                    }
                };

                let mut result = HashMap::new();
                result.insert("name".to_string(), Value::String(queue.clone()));

                let kv_handle = JOB_RUNTIME.get_or_init_kv()?;
                let kv_key = format!("jobs:paused:{}", queue);
                let paused_val = kv::kv_get(&kv_handle, &kv_key)?;

                match paused_val {
                    Value::String(ts) if !ts.is_empty() => {
                        result.insert("paused".to_string(), Value::Bool(true));
                        result.insert("paused_at".to_string(), Value::String(ts));
                    }
                    _ => {
                        result.insert("paused".to_string(), Value::Bool(false));
                    }
                }

                Ok(Value::Map(result))
            },
        },
    );

    // @ntnt assert_enqueued
    // @module std/jobs
    // @signature assert_enqueued(job_name: String, args?: Map) -> Result<Bool, String>
    // Assert that a job was enqueued in testing mode.
    //
    // Checks the test queue for a job with the given name. If args is provided,
    // performs a partial match — every key in args must match the corresponding
    // key in the job's payload. Returns Ok(true) on success, Err with a
    // descriptive message listing what was actually enqueued on failure.
    // Must call configure_queue(map { "mode": "testing" }) first.
    // @param job_name The job name to look for (e.g., "SendEmail")
    // @param args Optional map of payload keys to match (partial match)
    // @returns Ok(true) if found and matches, Err with details otherwise
    // @see_also assert_not_enqueued, drain_jobs, clear_jobs
    // @example assert_enqueued("SendEmail") ~ "Assert any SendEmail was enqueued"
    // @example assert_enqueued("SendEmail", map { "to": "alice@example.com" }) ~ "Assert SendEmail with specific args"
    module.insert(
        "assert_enqueued".to_string(),
        Value::NativeFunction {
            name: "assert_enqueued".to_string(),
            arity: 1,
            max_arity: 2,
            requires: None,
            func: |args| {
                if args.is_empty() {
                    return Err(IntentError::type_error(
                        "assert_enqueued() requires at least 1 argument (job_name)".to_string(),
                    ));
                }
                let job_name = match &args[0] {
                    Value::String(s) => s.clone(),
                    _ => {
                        return Err(IntentError::type_error(
                            "assert_enqueued() first argument must be a string job name"
                                .to_string(),
                        ))
                    }
                };

                let expected_args: Option<&HashMap<String, Value>> = if args.len() >= 2 {
                    match &args[1] {
                        Value::Map(m) => Some(m),
                        _ => {
                            return Err(IntentError::type_error(
                                "assert_enqueued() second argument must be a map".to_string(),
                            ))
                        }
                    }
                } else {
                    None
                };

                let tq = JOB_RUNTIME
                    .test_queue
                    .lock()
                    .map_err(|e| IntentError::runtime_error(format!("Lock error: {}", e)))?;

                let queue = match tq.as_ref() {
                    Some(q) => &q.jobs,
                    None => {
                        return Err(IntentError::runtime_error(
                            "assert_enqueued() requires testing mode. Call configure_queue(map { \"mode\": \"testing\" }) first.".to_string(),
                        ))
                    }
                };

                // Collect matching jobs
                let matching: Vec<&EnqueuedJob> = queue
                    .iter()
                    .filter(|j| j.job_type == job_name)
                    .collect();

                if matching.is_empty() {
                    let enqueued_types: Vec<String> =
                        queue.iter().map(|j| j.job_type.clone()).collect();
                    return Err(IntentError::runtime_error(format!(
                        "Expected '{}' to be enqueued, but it was not. Enqueued jobs: [{}]",
                        job_name,
                        enqueued_types.join(", ")
                    )));
                }

                // If args provided, check for partial match
                if let Some(expected) = expected_args {
                    for job in &matching {
                        let payload: serde_json::Value =
                            serde_json::from_str(&job.payload_json).unwrap_or(serde_json::Value::Null);
                        let all_match = expected.iter().all(|(k, v)| {
                            let expected_json =
                                crate::stdlib::kv::value_to_json_public(v);
                            payload.get(k).map(|actual| *actual == expected_json).unwrap_or(false)
                        });
                        if all_match {
                            return Ok(Value::ok(Value::Bool(true)));
                        }
                    }
                    // None matched the args
                    let payloads: Vec<String> =
                        matching.iter().map(|j| j.payload_json.clone()).collect();
                    return Err(IntentError::runtime_error(format!(
                        "Found {} '{}' job(s) enqueued, but none matched the expected args. Payloads: [{}]",
                        matching.len(),
                        job_name,
                        payloads.join(", ")
                    )));
                }

                Ok(Value::ok(Value::Bool(true)))
            },
        },
    );

    // @ntnt assert_not_enqueued
    // @module std/jobs
    // @signature assert_not_enqueued(job_name: String) -> Result<Bool, String>
    // Assert that a job was NOT enqueued in testing mode.
    //
    // Checks the test queue and returns an error if any job with the given name
    // is found. Returns Ok(true) if no such job was enqueued.
    // Must call configure_queue(map { "mode": "testing" }) first.
    // @param job_name The job name to check (e.g., "SendEmail")
    // @returns Ok(true) if not enqueued, Err with details if found
    // @see_also assert_enqueued, drain_jobs, clear_jobs
    // @example assert_not_enqueued("SendEmail") ~ "Assert no SendEmail was enqueued"
    module.insert(
        "assert_not_enqueued".to_string(),
        Value::NativeFunction {
            name: "assert_not_enqueued".to_string(),
            arity: 1,
            max_arity: 1,
            requires: None,
            func: |args| {
                if args.len() != 1 {
                    return Err(IntentError::type_error(
                        "assert_not_enqueued() requires 1 argument (job_name)".to_string(),
                    ));
                }
                let job_name = match &args[0] {
                    Value::String(s) => s.clone(),
                    _ => {
                        return Err(IntentError::type_error(
                            "assert_not_enqueued() argument must be a string job name".to_string(),
                        ))
                    }
                };

                let tq = JOB_RUNTIME
                    .test_queue
                    .lock()
                    .map_err(|e| IntentError::runtime_error(format!("Lock error: {}", e)))?;

                let queue = match tq.as_ref() {
                    Some(q) => &q.jobs,
                    None => {
                        return Err(IntentError::runtime_error(
                            "assert_not_enqueued() requires testing mode. Call configure_queue(map { \"mode\": \"testing\" }) first.".to_string(),
                        ))
                    }
                };

                let found: Vec<&EnqueuedJob> =
                    queue.iter().filter(|j| j.job_type == job_name).collect();

                if !found.is_empty() {
                    let payloads: Vec<String> =
                        found.iter().map(|j| j.payload_json.clone()).collect();
                    return Err(IntentError::runtime_error(format!(
                        "Expected '{}' NOT to be enqueued, but found {} instance(s). Payloads: [{}]",
                        job_name,
                        found.len(),
                        payloads.join(", ")
                    )));
                }

                Ok(Value::ok(Value::Bool(true)))
            },
        },
    );

    // @ntnt drain_jobs
    // @module std/jobs
    // @signature drain_jobs() -> Result<Int, String>
    // Execute all enqueued test jobs synchronously and return the count.
    //
    // Takes all jobs from the test queue and executes each via the job's perform
    // block synchronously in the current thread. Returns the number of jobs
    // executed. Useful for integration tests that need to verify side effects.
    // Must call configure_queue(map { "mode": "testing" }) first.
    // @returns Ok(Int) with count of jobs executed, or Err on failure
    // @see_also assert_enqueued, clear_jobs
    // @example drain_jobs() ~ "Execute all pending test jobs"
    module.insert(
        "drain_jobs".to_string(),
        Value::NativeFunction {
            name: "drain_jobs".to_string(),
            arity: 0,
            max_arity: 0,
            requires: None,
            func: |_args| {
                let jobs: Vec<EnqueuedJob> = {
                    let mut tq = JOB_RUNTIME
                        .test_queue
                        .lock()
                        .map_err(|e| IntentError::runtime_error(format!("Lock error: {}", e)))?;
                    match tq.as_mut() {
                        Some(q) => std::mem::take(&mut q.jobs),
                        None => {
                            return Err(IntentError::runtime_error(
                                "drain_jobs() requires testing mode. Call configure_queue(map { \"mode\": \"testing\" }) first.".to_string(),
                            ))
                        }
                    }
                };

                // Run ALL jobs before reporting errors — do not bail early with `?`
                // so that a single failure never silently discards remaining queued jobs.
                let mut executed: i64 = 0;
                let mut errors: Vec<String> = Vec::new();

                // drain_jobs() is a test helper. It should not re-evaluate the
                // application source file, because top-level drain_jobs() would recurse
                // through worker bootstrap. Tests register jobs inline, so a bare
                // interpreter is sufficient here.
                let mut drain_interp = crate::interpreter::Interpreter::new();

                for job in jobs {
                    let def = match JOB_RUNTIME.get_job(&job.job_type)? {
                        Some(d) => d,
                        None => {
                            errors.push(format!(
                                "drain_jobs(): no job definition found for '{}'",
                                job.job_type
                            ));
                            continue;
                        }
                    };

                    let payload_json: serde_json::Value =
                        serde_json::from_str(&job.payload_json).unwrap_or(serde_json::Value::Null);

                    // Convert serde_json::Value back to HashMap<String, Value>
                    let payload: HashMap<String, Value> = match payload_json {
                        serde_json::Value::Object(obj) => obj
                            .into_iter()
                            .map(|(k, v)| (k, crate::stdlib::kv::json_to_value_public(&v)))
                            .collect(),
                        _ => HashMap::new(),
                    };

                    match execute_in_worker(&mut drain_interp, &def, &payload) {
                        Ok(_) => executed += 1,
                        Err(e) => errors.push(format!(
                            "drain_jobs(): job '{}' failed: {}",
                            job.job_type, e
                        )),
                    }
                }

                if !errors.is_empty() {
                    return Err(IntentError::runtime_error(errors.join("\n")));
                }

                Ok(Value::ok(Value::Int(executed)))
            },
        },
    );

    // @ntnt clear_jobs
    // @module std/jobs
    // @signature clear_jobs() -> Result<Unit, String>
    // Clear all jobs from the test queue without executing them.
    //
    // Empties the test queue. Useful for resetting state between tests.
    // Must call configure_queue(map { "mode": "testing" }) first.
    // @returns Ok(Unit) on success, Err if not in testing mode
    // @see_also assert_enqueued, drain_jobs
    // @example clear_jobs() ~ "Clear all enqueued test jobs"
    module.insert(
        "clear_jobs".to_string(),
        Value::NativeFunction {
            name: "clear_jobs".to_string(),
            arity: 0,
            max_arity: 0,
            requires: None,
            func: |_args| {
                let mut tq = JOB_RUNTIME
                    .test_queue
                    .lock()
                    .map_err(|e| IntentError::runtime_error(format!("Lock error: {}", e)))?;
                match tq.as_mut() {
                    Some(q) => {
                        q.jobs.clear();
                        Ok(Value::ok(Value::Unit))
                    }
                    None => Err(IntentError::runtime_error(
                        "clear_jobs() requires testing mode. Call configure_queue(map { \"mode\": \"testing\" }) first.".to_string(),
                    )),
                }
            },
        },
    );

    // @ntnt retry_job
    // @module std/jobs
    // @module_description Background job queue with persistent storage
    // @signature retry_job(job_id: String) -> Result<Bool, String>
    // Re-queue a failed or dead job for another attempt.
    //
    // Resets the job's status to pending and clears its attempts and errors.
    // A retry already in backoff keeps its scheduled time. Returns Ok(true)
    // on success, Ok(false) unless the status is retrying, failed or dead.
    // This never replays an outcome_unknown job. Retrying a dead member of
    // a new tracked batch detaches it; the original outcome does not change.
    // @param job_id The ID of the job to retry
    // @returns Ok(true) if the job was re-queued, Ok(false) if the status is not retryable
    // @example retry_job("abc123") ~ "Re-queue a failed job"
    // @see_also cancel_job, job_status
    module.insert(
        "retry_job".to_string(),
        Value::NativeFunction {
            name: "retry_job".to_string(),
            arity: 1,
            max_arity: 1,
            requires: Some(RuntimeCapability::JobEnqueue),
            func: |args| {
                if args.len() != 1 {
                    return Err(IntentError::type_error(
                        "retry_job() requires 1 argument (job_id)".to_string(),
                    ));
                }
                let job_id = match &args[0] {
                    Value::String(s) => s.clone(),
                    _ => {
                        return Err(IntentError::type_error(
                            "retry_job() requires a string job ID".to_string(),
                        ))
                    }
                };
                match retry_job_by_id(&job_id)? {
                    RetryResult::Requeued(_) => Ok(Value::ok(Value::Bool(true))),
                    RetryResult::NotRetryable(_) => Ok(Value::ok(Value::Bool(false))),
                }
            },
        },
    );

    // @ntnt list_jobs
    // @module std/jobs
    // @module_description Background job queue with persistent storage
    // @signature list_jobs(opts?: Map) -> Result<Array<Map>, String>
    // List jobs with optional status and queue filters.
    //
    // Returns an array of job data maps. Pass a map with optional "status"
    // and/or "queue" keys to filter. Pass "limit" to cap the result count
    // (default 100).
    // @param opts Optional filter map with "status", "queue", "limit" keys
    // @returns Ok(Array of job data Maps)
    // @example list_jobs() ~ "List all jobs (up to 100)"
    // @example list_jobs(map { "status": "failed" }) ~ "List failed jobs"
    // @example list_jobs(map { "status": "dead", "limit": 10 }) ~ "List up to 10 dead jobs"
    // @see_also job_status, retry_job
    module.insert(
        "list_jobs".to_string(),
        Value::NativeFunction {
            name: "list_jobs".to_string(),
            arity: 0,
            max_arity: 1,
            requires: None,
            func: |args| {
                let (status, queue, limit) = if !args.is_empty() {
                    match &args[0] {
                        Value::Map(opts) => {
                            let sf = match opts.get("status") {
                                Some(Value::String(s)) => Some(s.clone()),
                                _ => None,
                            };
                            let qf = match opts.get("queue") {
                                Some(Value::String(s)) => Some(s.clone()),
                                _ => None,
                            };
                            let lim = match opts.get("limit") {
                                Some(Value::Int(n)) => (*n).max(1) as usize,
                                _ => 100,
                            };
                            (sf, qf, lim)
                        }
                        _ => (None, None, 100),
                    }
                } else {
                    (None, None, 100)
                };
                let results = list_jobs_filtered(ListJobsOpts {
                    status,
                    queue,
                    limit,
                })?;
                Ok(Value::ok(Value::Array(
                    results.into_iter().map(Value::Map).collect(),
                )))
            },
        },
    );

    // @ntnt delete_jobs
    // @module std/jobs
    // @module_description Background job queue with persistent storage
    // @signature delete_jobs(opts: Map) -> Result<Int, String>
    // Clear only completed, cancelled, dead, expired or resolved_non_success job history. Legacy failed
    // jobs can still run. Legacy cancellations carrying evidence of execution
    // are skipped. Age is measured from creation; records without a valid
    // creation time are skipped when filtering by age. Each removal checks that
    // the record is unchanged and unleased. A storage error can leave earlier
    // deletions committed. Uniqueness windows are independent of history.
    // @param opts Map with required "status" and optional nonnegative Int "older_than_secs"
    // @returns Ok(Int) with the actual deletion count, or Err for an invalid filter
    // @example delete_jobs(map { "status": "completed" }) ~ "Delete all completed jobs"
    // @example delete_jobs(map { "status": "dead", "older_than_secs": 604800 }) ~ "Delete dead jobs older than 7 days"
    // @see_also list_jobs, clear_jobs
    module.insert(
        "delete_jobs".to_string(),
        Value::NativeFunction {
            name: "delete_jobs".to_string(),
            arity: 1,
            max_arity: 1,
            requires: Some(RuntimeCapability::JobEnqueue),
            func: |args| {
                if args.len() != 1 {
                    return Err(IntentError::type_error(
                        "delete_jobs() requires 1 argument (opts map with 'status' key)"
                            .to_string(),
                    ));
                }
                let opts = match &args[0] {
                    Value::Map(m) => m,
                    _ => {
                        return Err(IntentError::type_error(
                            "delete_jobs() argument must be a map".to_string(),
                        ))
                    }
                };
                let Some(Value::String(status)) = opts.get("status") else {
                    return Ok(Value::err(Value::String(
                        "delete_jobs() requires a string status".into(),
                    )));
                };
                let older_than_secs = match opts.get("older_than_secs") {
                    None => None,
                    Some(Value::Int(n)) if *n >= 0 => Some(*n as u64),
                    _ => {
                        return Ok(Value::err(Value::String(
                            "older_than_secs must be a nonnegative integer".into(),
                        )))
                    }
                };
                let filter = DeleteJobsOpts {
                    status: status.clone(),
                    older_than_secs,
                };
                if let Err(error) = filter.validate() {
                    return Ok(Value::err(Value::String(error.to_string())));
                }
                let deleted = delete_jobs_filtered(filter)?;
                Ok(Value::ok(Value::Int(deleted)))
            },
        },
    );

    // @ntnt enqueue_batch
    // @module std/jobs
    // @signature enqueue_batch(job_name: String, args: Array<Map>) -> Result<Array<String>, String>
    // Enqueue multiple jobs of the same type in one call.
    //
    // Validates the job, all argument maps and unique payloads before writing.
    // Returns one ID per item. In persistent queues, a repeated unique item
    // returns the prior ID while its window is live. Testing mode captures
    // every item with a fresh ID.
    // A later failure cannot roll back earlier children. A failing persistent
    // parent that created a prefix records child_admission_partial rather than
    // retrying. Inspect the failed item and earlier IDs with job_reconciliation.
    // @param job_name The registered job name (e.g., "SendEmail")
    // @param args Array of payload maps — one job created per element
    // @returns Result containing array of job IDs, or error
    // @see_also enqueue, enqueue_at, enqueue_in
    // @error TypeError ~ "enqueue_batch() args[N] must be a map" fix: "Ensure every array element is a map"
    // @error RuntimeError ~ "Job 'X' is not registered" fix: "Define the job with: job X on queue { perform(...) { ... } }"
    // @example enqueue_batch("SendEmail", [map { "to": "alice@test.com" }, map { "to": "bob@test.com" }]) ~ "Enqueue 2 email jobs"
    // @example enqueue_batch("ProcessOrder", []) ~ "Empty array returns Ok([])"
    module.insert(
        "enqueue_batch".to_string(),
        Value::NativeFunction {
            name: "enqueue_batch".to_string(),
            arity: 2,
            max_arity: 2,
            requires: Some(crate::interpreter::RuntimeCapability::JobEnqueue),
            func: |args| {
                if args.len() != 2 {
                    return Err(IntentError::type_error(
                        "enqueue_batch() requires 2 arguments (job_name, args_array)".to_string(),
                    ));
                }

                let job_name = match &args[0] {
                    Value::String(s) => s.clone(),
                    _ => {
                        return Err(IntentError::type_error(
                            "enqueue_batch() first argument must be a string job name".to_string(),
                        ))
                    }
                };

                let items = match &args[1] {
                    Value::Array(arr) => arr.clone(),
                    _ => {
                        return Err(IntentError::type_error(
                            "enqueue_batch() second argument must be an array of maps".to_string(),
                        ))
                    }
                };

                // Preflight and publish against one definition even during hot reload.
                let Some(job_def) = JOB_RUNTIME.get_job(&job_name)? else {
                    return Err(IntentError::runtime_error(format!(
                        "Job '{}' is not registered. Define it with: job {} on <queue> {{ perform(...) {{ ... }} }}",
                        job_name, job_name
                    )));
                };

                // Empty array — return immediately
                if items.is_empty() {
                    return Ok(Value::ok(Value::array(vec![])));
                }

                // Guard against pathological batch sizes — each item is a KV write
                use outcome::MAX_BATCH_SIZE;
                if items.len() > MAX_BATCH_SIZE {
                    return Err(IntentError::runtime_error(format!(
                        "enqueue_batch() batch size {} exceeds maximum of {}",
                        items.len(),
                        MAX_BATCH_SIZE
                    )));
                }

                // Validate all items are maps before any writes (intentional double iteration:
                // first pass validates types, second pass writes to KV — ensures no partial
                // writes on type errors)
                for (i, item) in items.iter().enumerate() {
                    if !matches!(item, Value::Map(_)) {
                        return Err(IntentError::type_error(format!(
                            "enqueue_batch() args[{}] must be a map, got {}",
                            i,
                            item.type_name()
                        )));
                    }
                    reject_secret_job_payload(item).map_err(|e| IntentError::type_error(format!("enqueue_batch: item {i}: {e}")))?;
                    if job_def.options.contains_key("unique") && !valid_unique_payload(item) {
                        return Err(IntentError::type_error(format!("enqueue_batch: item {i} has a non-JSON unique job payload")));
                    }
                }

                // Use base timestamp + per-item offset to preserve FIFO ordering within
                // the batch — wall-clock resolution is too coarse for tight loops.
                let base_nanos = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos();
                let mut accepted = Vec::with_capacity(items.len());
                for (i, item) in items.into_iter().enumerate() {
                    let ts = format!("{:020}", base_nanos + i as u128);
                    match enqueue_internal_with_def(&job_def, &job_name, item, &ts, None, None, None) {
                        Ok(result) => accepted.push(result),
                        Err(e) => {
                            // A duplicate also returns an ID, but did not publish
                            // a new child. Keep only creations from this call.
                            let created = accepted.into_iter().filter_map(|result| match result {
                                EnqueueResult::Created(id) => Some(id),
                                EnqueueResult::Captured(_) | EnqueueResult::Deduplicated(_) => None,
                            }).collect();
                            outcome::partial(i, created);
                            return Err(IntentError::runtime_error(format!("enqueue_batch: item {i} failed: {e}")));
                        }
                    }
                }
                Ok(Value::ok(Value::array(accepted.into_iter().map(EnqueueResult::into_value).collect())))
            },
        },
    );

    // @ntnt batch
    // @module std/jobs
    // @signature batch(name: String, opts?: Map) -> Map
    // Create a new job batch that buffers enqueues until sealed.
    //
    // Returns a batch handle (Map with _batch_id field). Jobs enqueued via
    // enqueue(handle, job_name, args) are buffered in memory until seal() is called.
    // Batches are not durable until sealed — a process crash loses buffered jobs.
    // @param name Human-readable name for the batch (for observability)
    // @param opts Optional map with "on_success", "on_complete", "on_death" callback functions
    // @returns Batch handle map with _batch_id field
    // @gotcha Callback options are accepted but do not invoke application code. Internal callback records are not proof that an application handler ran.
    // @example batch("csv-import") ~ "Buffer an import"
    // @example batch("daily-report") ~ "Create batch without callbacks"
    // @see_also seal, batch_status, enqueue
    module.insert(
        "batch".to_string(),
        Value::NativeFunction {
            name: "batch".to_string(),
            arity: 1,
            max_arity: 2,
            requires: Some(crate::interpreter::RuntimeCapability::JobEnqueue),
            func: |args| {
                if args.is_empty() || args.len() > 2 {
                    return Err(IntentError::type_error(
                        "batch() requires 1-2 arguments (name, opts?)".to_string(),
                    ));
                }
                let name = match &args[0] {
                    Value::String(s) => s.clone(),
                    _ => {
                        return Err(IntentError::type_error(
                            "batch() first argument must be a string name".to_string(),
                        ))
                    }
                };
                let mut callback_names = Vec::new();
                if args.len() == 2 {
                    match &args[1] {
                        Value::Map(opts) => {
                            for key in ["on_success", "on_complete", "on_death"] {
                                if opts.contains_key(key) {
                                    callback_names.push(key.to_string());
                                }
                            }
                        }
                        _ => {
                            return Err(IntentError::type_error(
                                "batch() second argument must be a map".to_string(),
                            ))
                        }
                    }
                }
                let batch_id = Uuid::new_v4().to_string();
                let state = BatchState {
                    id: batch_id.clone(),
                    name,
                    callback_names,
                    buffered: Vec::new(),
                    created_at: timestamp_key(),
                    status: BatchStatus::Open,
                };
                let mut batches = BATCH_RUNTIME
                    .batches
                    .lock()
                    .map_err(|e| IntentError::runtime_error(format!("Batch lock error: {}", e)))?;
                // Lazily prune abandoned Open batches older than 1 hour.
                // Never prune Sealing batches — they're actively being flushed.
                let one_hour_nanos: u128 = 3_600_000_000_000;
                let now_nanos = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos();
                batches.retain(|_, s| {
                    if s.status == BatchStatus::Sealing {
                        return true; // never prune active seals
                    }
                    s.created_at.parse::<u128>().map_or(true, |created| {
                        now_nanos.saturating_sub(created) < one_hour_nanos
                    })
                });
                batches.insert(batch_id.clone(), state);
                emit_job_event(
                    "batch.created",
                    &[("batch_id", Value::String(batch_id.clone()))],
                );
                let mut handle = HashMap::new();
                handle.insert("_batch_id".to_string(), Value::String(batch_id));
                Ok(Value::Map(handle))
            },
        },
    );

    // @ntnt seal
    // @module std/jobs
    // @signature seal(batch_handle: Map) -> Result<Unit, String>
    // Publish a tracked batch and its distinct members together.
    //
    // Persistent stores accept up to 256 buffered inputs and 1 MiB of encoded
    // member records, ready keys, uniqueness keys and summary. Repeated unique
    // inputs count once. No members become visible before commit. An empty
    // batch completes immediately. Testing mode only captures jobs in memory.
    // @param batch_handle The batch handle returned by batch()
    // @returns Result<Unit, String>
    // @gotcha The callback options on batch() do not invoke application code.
    // @gotcha Idempotency is sequential only. Calling seal() after a batch is already sealed returns Ok (no-op). However, concurrent seal() calls while the first seal is still in progress return an error. Do not call seal() from multiple threads simultaneously.
    // @gotcha An unconfirmed seal is never resubmitted. Inspect the batch by ID. After a definite rejection the original buffer can be sealed again.
    // @example seal(b) ~ "Seal a batch after buffering all jobs"
    // @see_also batch, batch_status
    module.insert(
        "seal".to_string(),
        Value::NativeFunction {
            name: "seal".to_string(),
            arity: 1,
            max_arity: 1,
            requires: Some(crate::interpreter::RuntimeCapability::JobEnqueue),
            func: |args| {
                if args.len() != 1 {
                    return Err(IntentError::type_error(
                        "seal() requires 1 argument (batch_handle)".to_string(),
                    ));
                }
                let batch_id = match &args[0] {
                    Value::Map(m) => match m.get("_batch_id") {
                        Some(Value::String(bid)) => bid.clone(),
                        _ => {
                            return Err(IntentError::type_error(
                                "seal() requires a batch handle (map with _batch_id)".to_string(),
                            ))
                        }
                    },
                    _ => {
                        return Err(IntentError::type_error(
                            "seal() requires a batch handle".to_string(),
                        ))
                    }
                };

                // Step 1: Under lock — mark batch as "sealing" to block concurrent enqueues.
                // The batch stays in the map with Sealing status so other threads see it.
                let batch_state = {
                    let mut batches = BATCH_RUNTIME
                        .batches
                        .lock()
                        .map_err(|e| IntentError::runtime_error(format!("Batch lock error: {}", e)))?;

                    match batches.get_mut(&batch_id) {
                        Some(batch) if batch.status == BatchStatus::Sealing => {
                            // Another thread is already sealing this batch
                            return Err(IntentError::runtime_error(format!(
                                "Batch '{}' is being sealed by another thread",
                                batch_id
                            )));
                        }
                        Some(batch) => {
                            // Mark as sealing (stays in map so concurrent enqueues see it)
                            batch.status = BatchStatus::Sealing;
                            // Clone (not take/remove) so the Sealing entry stays in the map.
                            // This lets concurrent enqueue() calls see the Sealing status
                            // and get a clear error, rather than "batch not found".
                            BatchState {
                                id: batch.id.clone(),
                                name: batch.name.clone(),
                                callback_names: batch.callback_names.clone(),
                                buffered: batch.buffered.clone(),
                                created_at: batch.created_at.clone(),
                                status: BatchStatus::Sealing,
                            }
                        }
                        None => {
                            drop(batches);
                            let kv_handle = match batch::reseal_store(&batch_id)? {
                                None => return Ok(Value::ok(Value::Unit)),
                                Some(h) => h,
                            };
                            let meta_key = format!("jobs:batch:{}", batch_id);
                            return match kv::conditional::read(&kv_handle, &meta_key)?.map(|s| s.value()) {
                                Some(Value::Map(m)) => {
                                    // Only treat as idempotent if status is terminal
                                    let status = m.get("status").and_then(|v| match v {
                                        Value::String(s) => Some(s.as_str()),
                                        _ => None,
                                    });
                                    match status {
                                        Some("sealed") | Some("complete") => Ok(Value::ok(Value::Unit)),
                                        Some("sealing") => Err(IntentError::runtime_error(format!(
                                            "Batch '{}' has incomplete seal (status='sealing'). Previous seal may have crashed mid-flush.",
                                            batch_id
                                        ))),
                                        other => Err(IntentError::runtime_error(format!(
                                            "Batch '{}' has unexpected status '{}' in KV metadata (key: jobs:batch:{})",
                                            batch_id, other.unwrap_or("missing"), batch_id
                                        ))),
                                    }
                                }
                                _ => Err(IntentError::runtime_error(format!(
                                    "Batch '{}' not found",
                                    batch_id
                                ))),
                            };
                        }
                    }
                };
                // Never reopen an ambiguous send: an immediate worker can
                // consume all the original readiness before the reply arrives.
                let mut uncertain = false;
                let result = batch::seal(&batch_state, &mut uncertain);
                let mut batches = BATCH_RUNTIME.batches.lock().unwrap_or_else(|e| e.into_inner());
                if result.is_ok() || uncertain {
                    batches.remove(&batch_id);
                } else if let Some(batch) = batches.get_mut(&batch_id) {
                    batch.status = BatchStatus::Open;
                }
                result.map(|_|Value::ok(Value::Unit))
            },
        },
    );

    // @ntnt batch_status
    // @module std/jobs
    // @signature batch_status(batch_id_or_handle: Any) -> Result<Map, String>
    // Get the current status and counters for a batch.
    //
    // Accepts either a batch ID string or a batch handle map (with _batch_id field).
    // After seal, new batches return one committed summary. Expired members
    // count toward completion, not success. Unknown execution stays pending
    // until resolved. A confirmed non-success increments resolved_non_success,
    // not dead or cancelled.
    // Unsettled summaries do not expire; completed summaries expire after 24 hours.
    // @param batch_id_or_handle Batch ID string or batch handle map
    // @returns Result containing the batch metadata map or an error
    // @example batch_status(b) ~ "Get status of a sealed batch via handle"
    // @example batch_status("batch-abc-123") ~ "Get status by batch ID string"
    // @see_also batch, seal
    module.insert(
        "batch_status".to_string(),
        Value::NativeFunction {
            name: "batch_status".to_string(),
            arity: 1,
            max_arity: 1,
            requires: None,
            func: |args| {
                if args.len() != 1 {
                    return Err(IntentError::type_error(
                        "batch_status() requires 1 argument".to_string(),
                    ));
                }
                let batch_id = match &args[0] {
                    Value::String(s) => s.clone(),
                    Value::Map(m) => match m.get("_batch_id") {
                        Some(Value::String(bid)) => bid.clone(),
                        _ => {
                            return Err(IntentError::type_error(
                                "batch_status() argument must be a batch ID or handle".to_string(),
                            ))
                        }
                    },
                    _ => {
                        return Err(IntentError::type_error(
                            "batch_status() argument must be a batch ID string or handle"
                                .to_string(),
                        ))
                    }
                };
                let kv_handle = JOB_RUNTIME.get_or_init_kv()?;
                let meta_key = format!("jobs:batch:{}", batch_id);
                match kv::kv_get(&kv_handle, &meta_key)? {
                    Value::Unit => Err(IntentError::runtime_error(format!(
                        "Batch '{}' not found",
                        batch_id
                    ))),
                    Value::Map(mut m) => {
                        if batch::view(&mut m) {
                            return Ok(Value::ok(Value::Map(m)));
                        }
                        // Legacy batches use separate counter keys.
                        let cp = format!("jobs:batch:{}:counter", batch_id);
                        for counter in &["pending", "succeeded", "dead", "cancelled", "total"] {
                            if let Ok(Value::Int(n)) =
                                kv::kv_get(&kv_handle, &format!("{}:{}", cp, counter))
                            {
                                m.insert(counter.to_string(), Value::Int(n));
                            }
                        }
                        Ok(Value::ok(Value::Map(m)))
                    }
                    other => Ok(Value::ok(other)),
                }
            },
        },
    );

    // @ntnt batch_id
    // @module std/jobs
    // @signature batch_id() -> Option<String>
    // Returns the batch ID of the currently-executing job, or None.
    //
    // Available inside a job's perform block when the job belongs to a batch.
    // Use this to dynamically add more jobs to the same batch from within a job.
    // Returns None for jobs not associated with a batch.
    // Uses thread-local context set by the worker loop. Returns None when called outside a batch job.
    // @returns Option<String> — Some(batch_id) or None
    // @example let bid = batch_id() ~ "Get current job's batch ID"
    // @see_also batch, enqueue, enqueue_into
    module.insert(
        "batch_id".to_string(),
        Value::NativeFunction {
            name: "batch_id".to_string(),
            arity: 0,
            max_arity: 0,
            requires: None,
            func: |_args| {
                let bid = CURRENT_BATCH_ID.with(|c| c.borrow().clone());
                match bid {
                    Some(id) => Ok(Value::some(Value::String(id))),
                    None => Ok(Value::none()),
                }
            },
        },
    );

    // @ntnt enqueue_into
    // @module std/jobs
    // @signature enqueue_into(batch_id_or_handle: String | Map, job_type: String, args: Map) -> Result<String, String>
    // Dynamically add a job to a sealed batch.
    //
    // For new batches, adds one JSON map (1 MiB encoded member limit) with
    // the pending and total counts, or rejects it if closure won. A duplicate
    // in a live uniqueness window does not increase either count. Inspect an
    // unconfirmed add by its candidate ID before deciding whether to retry.
    // @param batch_id_or_handle Batch ID string or batch handle map (from batch_id() or batch())
    // @param job_type The registered job type name
    // @param args The job payload map
    // @returns Result<String, String> — Ok(job_id) or Err(message)
    // @example enqueue_into(unwrap(batch_id()), "ProcessChild", map { "id": child.id }) ~ "Add a child job to the current batch"
    // @see_also batch, batch_id, enqueue, seal
    module.insert(
        "enqueue_into".to_string(),
        Value::NativeFunction {
            name: "enqueue_into".to_string(),
            arity: 3,
            max_arity: 3,
            requires: Some(crate::interpreter::RuntimeCapability::JobEnqueue),
            func: |args| {
                if args.len() != 3 {
                    return Err(IntentError::type_error(
                        "enqueue_into() requires 3 arguments (batch_id, job_type, args)"
                            .to_string(),
                    ));
                }
                let batch_id =
                    match &args[0] {
                        Value::String(s) => s.clone(),
                        Value::Map(m) => match m.get("_batch_id") {
                            Some(Value::String(bid)) => bid.clone(),
                            _ => return Err(IntentError::type_error(
                                "enqueue_into() first argument must be a batch ID string or handle"
                                    .to_string(),
                            )),
                        },
                        _ => {
                            return Err(IntentError::type_error(
                                "enqueue_into() first argument must be a batch ID string or handle"
                                    .to_string(),
                            ))
                        }
                    };
                let job_type = match &args[1] {
                    Value::String(s) => s.clone(),
                    _ => {
                        return Err(IntentError::type_error(
                            "enqueue_into() second argument must be a job type string".to_string(),
                        ))
                    }
                };
                let payload = args[2].clone();

                match enqueue_to_sealed_batch(&batch_id, &job_type, payload) {
                    Ok(job_id) => Ok(Value::ok(Value::String(job_id))),
                    Err(e) => Err(e),
                }
            },
        },
    );

    // Drain both old and new internal notification records. This empty
    // body deliberately never runs application callback code.
    // Registration is idempotent (first call wins), so it is safe to call init()
    // multiple times in tests or when importing std/jobs more than once.
    let _ = JOB_RUNTIME.register_job(JobDefinition {
        name: "_BatchCallback".to_string(),
        queue: "_batch_callbacks".to_string(),
        options: HashMap::new(),
        perform_params: vec![],
        perform_contract: None,
        perform_body: crate::ast::Block { statements: vec![] },
        on_failure: None,
    });

    module
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) mod batch_boundary;
    mod selection;

    /// Serialize tests that use the global JOB_RUNTIME.
    /// Parallel tests that call reset() or configure_queue() will race.
    /// pub(crate) so interpreter.rs tests that touch JOB_RUNTIME can use the same lock.
    pub(crate) static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn with_clean_runtime<F: FnOnce()>(f: F) {
        // unwrap_or_else recovers from poisoned mutex (a previous test panicked
        // while holding the lock — we still need to run subsequent tests)
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        JOB_RUNTIME.reset();
        BATCH_RUNTIME.reset();
        f();
    }

    #[test]
    fn worker_log_throttle_admits_once_per_interval_and_counts_suppressed() {
        let mut throttle = LogThrottle::new();
        let start = std::time::Instant::now();
        let interval = std::time::Duration::from_secs(5);
        assert_eq!(throttle.admit(start, interval), Some(0));
        for step in 1..=40 {
            let now = start + std::time::Duration::from_millis(step * 25);
            assert_eq!(throttle.admit(now, interval), None);
        }
        assert_eq!(throttle.admit(start + interval, interval), Some(40));
        assert_eq!(
            throttle.admit(
                start + interval + std::time::Duration::from_millis(1),
                interval
            ),
            None
        );
        assert_eq!(throttle.admit(start + interval * 2, interval), Some(1));
    }

    fn contention_error(label: &str) -> IntentError {
        IntentError::runtime_error(format!("job state storage operation failed ({label})"))
    }

    /// Drives a `DeferredLog` at explicit synthetic offsets from a fixed base
    /// instant, so episode timing is asserted without sleeping.
    struct Probe {
        episode: Option<ContentionEpisode>,
        log: DeferredLog,
        base: std::time::Instant,
    }

    impl Probe {
        fn new() -> Self {
            Probe {
                episode: None,
                log: DeferredLog::new(),
                base: std::time::Instant::now(),
            }
        }

        fn at(&mut self, millis: u64, kind: &str, error: &IntentError) -> Option<String> {
            self.log.record(
                self.base + std::time::Duration::from_millis(millis),
                kind,
                "default",
                &mut self.episode,
                kv::conditional::contention_label(error),
                error,
            )
        }
    }

    #[test]
    fn worker_deferred_contention_stays_quiet_until_it_persists() {
        let mut probe = Probe::new();
        let error = contention_error("local_busy");
        assert_eq!(probe.at(0, "claim", &error), None);
        assert_eq!(probe.at(1_999, "claim", &error), None);
        let warning = probe.at(2_000, "claim", &error).unwrap();
        assert!(
            warning.contains("job claim still deferred after 2000ms of contention"),
            "{warning}"
        );
        assert!(
            warning.contains("band=default label=local_busy retries=3"),
            "{warning}"
        );
        assert!(warning.contains("still retrying"), "{warning}");
        assert!(!warning.contains("Runtime error") && !warning.contains("failed"));
        // The warning itself is throttled while the episode continues.
        assert_eq!(probe.at(2_100, "claim", &error), None);
        let warning = probe.at(7_000, "claim", &error).unwrap();
        assert!(warning.contains("after 7000ms"), "{warning}");
        assert!(warning.contains("retries=5"), "{warning}");
        assert!(warning.contains("(1 similar suppressed)"), "{warning}");
    }

    #[test]
    fn worker_deferred_success_only_resets_its_own_episode() {
        let mut probe = Probe::new();
        let busy = contention_error("local_busy");
        assert!(probe.at(0, "claim", &busy).is_none());
        let mut other = None;
        assert!(probe
            .log
            .record(
                probe.base + std::time::Duration::from_secs(1),
                "claim",
                "other",
                &mut other,
                Some("local_busy"),
                &busy
            )
            .is_none());
        probe.episode = None;
        assert!(probe.at(2_000, "claim", &busy).is_none());
        let warning = probe
            .log
            .record(
                probe.base + std::time::Duration::from_secs(3),
                "claim",
                "other",
                &mut other,
                Some("local_busy"),
                &busy,
            )
            .unwrap();
        assert!(warning.contains("band=other label=local_busy retries=2"));
    }

    #[test]
    fn worker_deferred_non_contention_is_visible_after_contention_warning() {
        let mut probe = Probe::new();
        let contention = contention_error("local_busy");
        let failure = IntentError::runtime_error("job state storage operation failed");
        assert_eq!(probe.at(0, "claim", &contention), None);
        assert!(probe.at(2_000, "claim", &contention).is_some());
        let message = probe.at(2_100, "claim", &failure).unwrap();
        assert!(
            message.contains("job claim deferred: Runtime error"),
            "{message}"
        );
        assert!(
            message.contains("job state storage operation failed"),
            "{message}"
        );
        // Non-contention failures keep their existing throttle.
        assert_eq!(probe.at(2_200, "claim", &failure), None);
        let message = probe.at(7_100, "claim", &failure).unwrap();
        assert!(message.contains("(1 similar suppressed)"), "{message}");
        // A non-contention failure ends the contention episode, so resumed
        // contention must persist for the full window again.
        assert_eq!(probe.at(7_200, "claim", &contention), None);
        let warning = probe.at(9_200, "claim", &contention).unwrap();
        assert!(warning.contains("after 2000ms"), "{warning}");
        assert!(warning.contains("retries=2"), "{warning}");
    }

    #[test]
    fn worker_deferred_contention_labels_cover_busy_and_conflict() {
        for label in ["local_busy", "migration_busy", "busy", "conflict"] {
            let error = contention_error(label);
            assert!(kv::conditional::is_contention_error(&error), "{error}");
            assert_eq!(kv::conditional::contention_label(&error), Some(label));
        }
        assert!(!kv::conditional::is_contention_error(
            &IntentError::runtime_error("job state storage operation failed")
        ));
    }

    #[test]
    fn worker_deferred_real_sqlite_busy_is_quiet_then_warns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker-deferred-busy.db");
        let handle = kv::open_kv(path.to_str().unwrap()).unwrap();
        // Hold a real write lock through the controlled point so both paths
        // fail with the storage layer's own labelled contention.
        let writer = rusqlite::Connection::open(&path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let claim_error = match kv::job_leases::claim(
            &handle,
            "jobs:pending:05:",
            "jobs:pending:05:~",
            "deferred-test",
            60_000,
        ) {
            Ok(_) => panic!("claim unexpectedly succeeded under a held write lock"),
            Err(error) => error,
        };
        let recovery_error = match kv::job_leases::recover(&handle, 1) {
            Ok(_) => panic!("recovery unexpectedly succeeded under a held write lock"),
            Err(error) => error,
        };
        for (kind, error) in [("claim", claim_error), ("recovery", recovery_error)] {
            let mut probe = Probe::new();
            assert_eq!(probe.at(0, kind, &error), None);
            let warning = probe.at(2_000, kind, &error).unwrap();
            assert!(
                warning.contains(&format!("job {kind} still deferred")),
                "{warning}"
            );
            assert!(warning.contains("label=busy retries=2"), "{warning}");
        }
        writer.execute_batch("ROLLBACK").unwrap();
        assert!(kv::job_leases::recover(&handle, 1).is_ok());
        assert!(kv::job_leases::claim(
            &handle,
            "jobs:pending:05:",
            "jobs:pending:05:~",
            "deferred-test",
            60_000
        )
        .unwrap()
        .is_none());
    }

    #[test]
    fn worker_private_retry_uses_fast_and_periodic_long_budgets() {
        assert_eq!(worker_private_retry_timeout(1), WORKER_PRIVATE_FAST_TIMEOUT);
        assert_eq!(
            worker_private_retry_timeout(WORKER_PRIVATE_LONG_RETRY_EVERY),
            WORKER_PRIVATE_STARTUP_TIMEOUT
        );
    }

    #[test]
    fn late_cancellation_keeps_selected_replay_error() {
        // The signal policy and worker registry are process-wide.
        const CHILD: &str = "NTNT_TEST_LATE_START_CANCEL";
        if std::env::var_os(CHILD).is_none() {
            let mut child =
                crate::system_fixture::Fixture::start_with_command("", &[(CHILD, "1")], |file| {
                    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
                    let dir = file.parent().unwrap();
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                            .unwrap();
                    }
                    cmd.current_dir(dir)
                        .env_remove("NTNT_WORKER_GROUP")
                        .env_remove("NTNT_CONTROL_SOCKET")
                        .args([
                            "--exact",
                            "stdlib::jobs::tests::late_cancellation_keeps_selected_replay_error",
                            "--nocapture",
                        ]);
                    cmd
                });
            assert!(
                child.wait().success() && child.stdout().contains("REPLAY_ERROR_RETAINED"),
                "{} {}",
                child.stdout(),
                child.stderr()
            );
            return;
        }
        let mut opts = HashMap::new();
        #[cfg(unix)]
        opts.insert("control_socket".to_string(), Value::String("s".into()));
        opts.insert("concurrency".to_string(), Value::Int(1));
        JOB_RUNTIME.set_source_file("missing.tnt".to_owned());
        *JOB_RUNTIME.kv_url.lock().unwrap() = "sqlite::memory:".to_string();
        use_host_shutdown_handler();
        CURRENT_CANCEL_TOKEN.set(Some(Arc::new(CancelToken::new())));
        CANCEL_IN_CLEANUP.set(true);
        let Value::NativeFunction { func, .. } = init().remove("work_jobs").unwrap() else {
            unreachable!()
        };
        let result = func(&[Value::Map(opts)]);
        assert!(is_current_task_cancelled(), "cleanup hook not reached");
        assert!(result.unwrap_err().to_string().contains("missing.tnt"));
        println!("REPLAY_ERROR_RETAINED");
    }

    #[test]
    fn replay_outcome_is_chosen_by_the_reporting_worker() {
        let token = Arc::new(CancelToken::new());
        let previous = CURRENT_CANCEL_TOKEN.replace(Some(token.clone()));
        let error = IntentError::runtime_error("independent setup failure");
        let genuine = replay_failure(&error);
        token.cancel();
        let cancelled = replay_failure(&IntentError::runtime_error("cancelled while waiting"));
        CURRENT_CANCEL_TOKEN.set(previous);
        assert!(genuine.unwrap_err().contains("independent setup failure"));
        assert!(
            matches!(cancelled, Ok(None)),
            "cancellation reported as failure"
        );
    }

    #[test]
    fn replay_cutoff_uses_worker_readiness_not_receiver_scheduling() {
        use std::sync::mpsc;
        let now = std::time::Instant::now();
        let cutoff = now - std::time::Duration::from_millis(1);
        for (completed, late) in [(cutoff, false), (now, true)] {
            let (tx, rx) = mpsc::channel();
            let (start, gate) = mpsc::channel();
            tx.send(Ok(Some((completed, start)))).unwrap();
            let result = await_worker(&rx, cutoff, || false, &StagedWorkers::default());
            if late {
                assert!(result
                    .unwrap_err()
                    .to_string()
                    .contains("initialization failed"));
                assert!(gate.recv().is_err());
            } else {
                result.unwrap().unwrap().send(()).unwrap();
                gate.recv().unwrap();
            }
        }
    }

    #[test]
    fn interruption_breaks_a_silent_replay_and_rejects_its_late_gate() {
        use std::sync::mpsc;
        let (report, reports) = mpsc::channel();
        let (start, worker) = mpsc::channel();
        // The sender is live, but cannot report during this call. Use the
        // hang guard instead of racing the normal startup deadline.
        let token = Arc::new(CancelToken::new());
        let staged = StagedWorkers(vec![token.clone()]);
        let result = await_worker(
            &reports,
            std::time::Instant::now() + crate::system_fixture::HANG_GUARD,
            || {
                token.cancel(); // Direct runtime shutdown cancels the worker, not the caller.
                false
            },
            &staged,
        );
        assert!(result.unwrap().is_none());
        drop(reports);
        assert!(report
            .send(Ok(Some((std::time::Instant::now(), start))))
            .is_err());
        assert_eq!(worker.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    }

    #[test]
    fn worker_resource_retries_transient_startup_failure() {
        let mut attempts = 0;
        let mut waits = 0;
        let resource = retry_worker_resource(
            5,
            || {
                attempts += 1;
                if attempts < 3 {
                    Err(IntentError::runtime_error("transient startup failure"))
                } else {
                    Ok("ready")
                }
            },
            |delay| {
                assert_eq!(delay, std::time::Duration::from_secs(1));
                waits += 1;
                false
            },
        );
        assert_eq!(resource, Some("ready"));
        assert_eq!(attempts, 3);
        assert_eq!(waits, 2);
    }

    #[test]
    fn worker_resource_falls_back_after_bounded_failures() {
        let mut attempts = 0;
        let mut waits = 0;
        let resource = retry_worker_resource::<()>(
            3,
            || {
                attempts += 1;
                Err(IntentError::runtime_error("persistent startup failure"))
            },
            |_| {
                waits += 1;
                false
            },
        );
        assert!(resource.is_none());
        assert_eq!(attempts, 3);
        assert_eq!(waits, 2);
    }

    #[test]
    fn recovery_gate_allows_one_process_worker_per_interval() {
        let runtime = Arc::new(JobRuntime::new());
        let now = std::time::Instant::now();
        {
            let mut gate = runtime.recovery_gate.lock().unwrap();
            gate.next_at = now;
            gate.in_flight = false;
        }
        let barrier = Arc::new(std::sync::Barrier::new(33));
        let winners = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut threads = Vec::new();
        for _ in 0..32 {
            let runtime = Arc::clone(&runtime);
            let barrier = Arc::clone(&barrier);
            let winners = Arc::clone(&winners);
            threads.push(std::thread::spawn(move || {
                barrier.wait();
                if let Some(permit) = runtime.begin_recovery(now) {
                    winners.fetch_add(1, AtomicOrdering::Relaxed);
                    permit.finish(now, false);
                }
            }));
        }
        barrier.wait();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(winners.load(AtomicOrdering::Relaxed), 1);
        assert!(runtime
            .begin_recovery(now + std::time::Duration::from_secs(4))
            .is_none());
        runtime
            .begin_recovery(now + std::time::Duration::from_secs(5))
            .unwrap()
            .finish(now + std::time::Duration::from_secs(5), true);
        assert!(runtime
            .begin_recovery(now + std::time::Duration::from_millis(5_024))
            .is_none());
        runtime
            .begin_recovery(now + std::time::Duration::from_millis(5_025))
            .unwrap()
            .finish(now + std::time::Duration::from_millis(5_025), false);
    }

    #[test]
    fn persistent_probe_job_scope_cleans_success_error_panic_and_preserves_worker() {
        use super::super::net::persistent::tests::{eval, install_fake, live, SERIAL};
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        with_clean_runtime(|| {
            let baseline = live();
            let mut interp = crate::interpreter::Interpreter::new();
            interp.set_execution_mode(crate::interpreter::ExecutionMode::Job);
            install_fake(&mut interp);
            eval(&mut interp, "let worker_handle = test_probe_open()").unwrap();
            let payload = Value::Map(HashMap::from([(
                "nested".into(),
                Value::array(vec![interp.get_global("worker_handle").unwrap()]),
            )]));
            assert!(reject_secret_job_payload(&payload)
                .unwrap_err()
                .to_string()
                .contains("ProbeHandle"));
            interp.define_in_scope(
                "test_panic".into(),
                Value::NativeFunction {
                    name: "test_panic".into(),
                    arity: 0,
                    max_arity: 0,
                    requires: None,
                    func: |_| panic!("probe job unwind fixture"),
                },
            );
            for (index, body) in ["h", "test_probe_fail()", "test_panic()", "h"]
                .into_iter()
                .enumerate()
            {
                let def = parse_job_def(&format!("job ProbeScope{index} on q {{ perform() {{ let h = test_probe_open()\nlet cycle = fn() {{ h }}\n{body} }} }}"));
                let result = execute_in_worker(&mut interp, &def, &HashMap::new());
                assert_eq!(live(), baseline + 1, "job resources leaked for {body}");
                assert_eq!(result.is_ok(), body == "h");
            }
            drop(interp);
            assert_eq!(live(), baseline);
        });
    }

    #[test]
    fn secret_values_are_rejected_from_job_payloads() {
        let payload = Value::Map(HashMap::from([(
            "token".to_string(),
            Value::Secret(
                crate::interpreter::SecretValue::new("JOB_SECRET", "job-secret-canary")
                    .expect("valid secret"),
            ),
        )]));

        let error = reject_secret_job_payload(&payload).expect_err("jobs must reject secrets");
        assert!(error.to_string().contains("require_secret"));
        assert!(!error.to_string().contains("job-secret-canary"));
    }

    /// Set up an isolated in-memory SQLite KV store for the duration of a test.
    /// Uses `sqlite::memory:` for a clean, isolated DB per test.
    /// The `db_name` parameter is kept for API compatibility but is ignored.
    fn with_temp_kv<F: FnOnce(&Value)>(_db_name: &str, f: F) {
        with_clean_runtime(|| {
            if let Ok(mut u) = JOB_RUNTIME.kv_url.lock() {
                *u = "sqlite::memory:".to_string();
            }
            let kv = JOB_RUNTIME.get_or_init_kv().unwrap();
            f(&kv);
            // Clear the cached handle so the next test gets a fresh in-memory DB.
            if let Ok(mut h) = JOB_RUNTIME.kv_handle_info.lock() {
                *h = None;
            }
            if let Ok(mut u) = JOB_RUNTIME.kv_url.lock() {
                *u = DEFAULT_STORE.to_string();
            }
        });
    }

    /// Create a minimal JobDefinition for tests (no perform body needed for registry tests).
    fn test_job_def(name: &str, queue: &str) -> JobDefinition {
        JobDefinition {
            name: name.to_string(),
            queue: queue.to_string(),
            options: HashMap::new(),
            perform_params: vec![],
            perform_contract: None,
            perform_body: crate::ast::Block { statements: vec![] },
            on_failure: None,
        }
    }

    fn test_job_def_with_opts(
        name: &str,
        queue: &str,
        options: HashMap<String, JobOptionValue>,
    ) -> JobDefinition {
        JobDefinition {
            name: name.to_string(),
            queue: queue.to_string(),
            options,
            perform_params: vec![],
            perform_contract: None,
            perform_body: crate::ast::Block { statements: vec![] },
            on_failure: None,
        }
    }

    #[test]
    fn test_register_job() {
        with_clean_runtime(|| {
            let result = JOB_RUNTIME.register_job(test_job_def("TestJob", "default"));
            assert!(result.is_ok());

            let job = JOB_RUNTIME.get_job("TestJob").unwrap();
            assert!(job.is_some());
            let def = job.unwrap();
            assert_eq!(def.name, "TestJob");
            assert_eq!(def.queue, "default");
        });
    }

    #[test]
    fn test_duplicate_job_registration_is_idempotent() {
        with_clean_runtime(|| {
            JOB_RUNTIME
                .register_job(test_job_def("DupJob", "default"))
                .unwrap();

            // Second registration is idempotent — returns Ok, first definition wins
            let result = JOB_RUNTIME.register_job(test_job_def("DupJob", "other"));
            assert!(
                result.is_ok(),
                "Duplicate registration should be idempotent"
            );

            // First registration's queue is preserved
            let job = JOB_RUNTIME.get_job("DupJob").unwrap().unwrap();
            assert_eq!(job.queue, "default", "First registration should win");
        });
    }

    #[test]
    fn test_get_nonexistent_job() {
        with_clean_runtime(|| {
            let result = JOB_RUNTIME.get_job("NoSuchJob").unwrap();
            assert!(result.is_none());
        });
    }

    #[test]
    fn test_job_options() {
        with_clean_runtime(|| {
            let mut options = HashMap::new();
            options.insert("retry".to_string(), JobOptionValue::Int(5));
            options.insert("timeout".to_string(), JobOptionValue::Int(120));

            JOB_RUNTIME
                .register_job(test_job_def_with_opts("OptsJob", "default", options))
                .unwrap();

            let def = JOB_RUNTIME.get_job("OptsJob").unwrap().unwrap();
            assert!(matches!(
                def.options.get("retry"),
                Some(JobOptionValue::Int(5))
            ));
            assert!(matches!(
                def.options.get("timeout"),
                Some(JobOptionValue::Int(120))
            ));
        });
    }

    #[test]
    fn test_enqueue_unregistered_job() {
        with_clean_runtime(|| {
            let module = init();
            let enqueue_fn = match module.get("enqueue").unwrap() {
                Value::NativeFunction { func, .. } => func,
                _ => panic!("Expected NativeFunction"),
            };

            let result = enqueue_fn(&[
                Value::String("NonexistentJob".to_string()),
                Value::Map(HashMap::new()),
            ]);
            assert!(result.is_err());
            let err = format!("{}", result.unwrap_err());
            assert!(err.contains("not registered"));
        });
    }

    #[test]
    fn test_enqueue_to_kv() {
        with_clean_runtime(|| {
            // Register a job
            JOB_RUNTIME
                .register_job(test_job_def("EmailJob", "emails"))
                .unwrap();

            // Configure with in-memory SQLite
            let module = init();
            let configure_fn = match module.get("configure_queue").unwrap() {
                Value::NativeFunction { func, .. } => func,
                _ => panic!("Expected NativeFunction"),
            };
            let mut opts = HashMap::new();
            opts.insert(
                "store".to_string(),
                Value::String("sqlite::memory:".to_string()),
            );
            configure_fn(&[Value::Map(opts)]).unwrap();

            // Enqueue
            let enqueue_fn = match module.get("enqueue").unwrap() {
                Value::NativeFunction { func, .. } => func,
                _ => panic!("Expected NativeFunction"),
            };
            let mut payload = HashMap::new();
            payload.insert(
                "to".to_string(),
                Value::String("alice@example.com".to_string()),
            );
            let result =
                enqueue_fn(&[Value::String("EmailJob".to_string()), Value::Map(payload)]).unwrap();

            // Result should be Ok(job_id_string)
            match result {
                Value::EnumValue {
                    variant, values, ..
                } if variant == "Ok" => {
                    assert_eq!(values.len(), 1);
                    match &values[0] {
                        Value::String(id) => {
                            assert!(!id.is_empty());
                            // Check job_status
                            let status_fn = match module.get("job_status").unwrap() {
                                Value::NativeFunction { func, .. } => func,
                                _ => panic!("Expected NativeFunction"),
                            };
                            let status_result = status_fn(&[Value::String(id.clone())]).unwrap();
                            match status_result {
                                Value::EnumValue {
                                    variant, values, ..
                                } if variant == "Ok" => match &values[0] {
                                    Value::Map(data) => {
                                        assert!(
                                            matches!(data.get("status"), Some(Value::String(s)) if s == "pending")
                                        );
                                        assert!(
                                            matches!(data.get("type"), Some(Value::String(s)) if s == "EmailJob")
                                        );
                                        assert!(
                                            matches!(data.get("queue"), Some(Value::String(s)) if s == "emails")
                                        );
                                    }
                                    _ => panic!("Expected Map in status Ok"),
                                },
                                _ => panic!("Expected Ok from job_status"),
                            }
                        }
                        _ => panic!("Expected String job ID"),
                    }
                }
                _ => panic!("Expected Ok result from enqueue: {:?}", result),
            }
        });
    }

    #[test]
    fn test_cancel_job() {
        with_clean_runtime(|| {
            // Register and configure
            JOB_RUNTIME
                .register_job(test_job_def("CancelJob", "default"))
                .unwrap();

            let module = init();
            let configure_fn = match module.get("configure_queue").unwrap() {
                Value::NativeFunction { func, .. } => func,
                _ => panic!("Expected NativeFunction"),
            };
            let mut opts = HashMap::new();
            opts.insert(
                "store".to_string(),
                Value::String("sqlite::memory:".to_string()),
            );
            configure_fn(&[Value::Map(opts)]).unwrap();

            // Enqueue
            let enqueue_fn = match module.get("enqueue").unwrap() {
                Value::NativeFunction { func, .. } => func,
                _ => panic!("Expected NativeFunction"),
            };
            let result = enqueue_fn(&[
                Value::String("CancelJob".to_string()),
                Value::Map(HashMap::new()),
            ])
            .unwrap();

            let job_id = match result {
                Value::EnumValue { values, .. } => match &values[0] {
                    Value::String(s) => s.clone(),
                    _ => panic!("Expected string job ID"),
                },
                _ => panic!("Expected Ok"),
            };

            // Cancel
            let cancel_fn = match module.get("cancel_job").unwrap() {
                Value::NativeFunction { func, .. } => func,
                _ => panic!("Expected NativeFunction"),
            };
            let cancel_result = cancel_fn(&[Value::String(job_id.clone())]).unwrap();
            match cancel_result {
                Value::EnumValue {
                    variant, values, ..
                } if variant == "Ok" => {
                    assert!(matches!(&values[0], Value::Bool(true)));
                }
                _ => panic!("Expected Ok(true) from cancel"),
            }

            // Verify status is cancelled
            let status_fn = match module.get("job_status").unwrap() {
                Value::NativeFunction { func, .. } => func,
                _ => panic!("Expected NativeFunction"),
            };
            let status = status_fn(&[Value::String(job_id)]).unwrap();
            match status {
                Value::EnumValue {
                    variant, values, ..
                } if variant == "Ok" => match &values[0] {
                    Value::Map(data) => {
                        assert!(
                            matches!(data.get("status"), Some(Value::String(s)) if s == "cancelled")
                        );
                    }
                    _ => panic!("Expected Map"),
                },
                _ => panic!("Expected Ok from status"),
            }
        });
    }

    #[test]
    fn test_configure_queue_invalid_url() {
        with_clean_runtime(|| {
            let module = init();
            let configure_fn = match module.get("configure_queue").unwrap() {
                Value::NativeFunction { func, .. } => func,
                _ => panic!("Expected NativeFunction"),
            };
            let mut opts = HashMap::new();
            opts.insert(
                "store".to_string(),
                Value::String("invalid://something".to_string()),
            );
            let result = configure_fn(&[Value::Map(opts)]);
            assert!(result.is_err());
            let err = format!("{}", result.unwrap_err());
            assert!(err.contains("Invalid store URL") || err.contains("Use a file path"));
        });
    }

    #[test]
    fn test_timestamp_key_ordering() {
        let k1 = timestamp_key();
        // Ensure it's 20 chars zero-padded
        assert_eq!(k1.len(), 20);
        assert!(k1.chars().all(|c| c.is_ascii_digit()));

        // Two calls should produce non-decreasing keys
        std::thread::sleep(std::time::Duration::from_millis(1));
        let k2 = timestamp_key();
        assert!(k2 >= k1);
    }

    // -----------------------------------------------------------------------
    // New tests for backoff, execute helpers, and enqueue_at/enqueue_in
    // -----------------------------------------------------------------------

    #[test]
    fn test_calculate_backoff_exponential() {
        // Default: base=5, attempt=0 → 5*1=5
        assert_eq!(calculate_backoff("exponential", 0, 5), 5);
        // attempt=1 → 5*2=10
        assert_eq!(calculate_backoff("exponential", 1, 5), 10);
        // attempt=2 → 5*4=20
        assert_eq!(calculate_backoff("exponential", 2, 5), 20);
        // Capped at 3600
        assert_eq!(calculate_backoff("exponential", 100, 5), 3600);
    }

    #[test]
    fn test_calculate_backoff_linear() {
        assert_eq!(calculate_backoff("linear", 0, 10), 0);
        assert_eq!(calculate_backoff("linear", 1, 10), 10);
        assert_eq!(calculate_backoff("linear", 3, 10), 30);
    }

    #[test]
    fn test_calculate_backoff_constant() {
        assert_eq!(calculate_backoff("constant", 0, 15), 15);
        assert_eq!(calculate_backoff("constant", 10, 15), 15);
    }

    #[test]
    fn test_calculate_backoff_unknown_defaults_to_exponential() {
        // Unknown strategy falls through to exponential
        assert_eq!(calculate_backoff("unknown", 1, 5), 10);
    }

    #[test]
    fn test_execute_in_worker_empty_body() {
        // A job with an empty perform body should return Unit
        let def = test_job_def("EmptyJob", "default");
        let mut interp = crate::interpreter::Interpreter::new();
        let result = execute_in_worker(&mut interp, &def, &HashMap::new());
        assert!(result.is_ok(), "Empty body should succeed: {:?}", result);
    }

    /// Helper: parse ntnt source containing a job declaration and return the JobDefinition.
    pub(super) fn parse_job_def(src: &str) -> JobDefinition {
        use crate::lexer::Lexer;
        use crate::parser::Parser;
        let tokens: Vec<_> = Lexer::new(src).collect();
        let ast = Parser::new(tokens).parse().expect("parse failed");
        let job_name = src
            .split_whitespace()
            .skip_while(|&t| t != "job")
            .nth(1)
            .expect("no job name after 'job'")
            .to_string();
        let mut interp = crate::interpreter::Interpreter::new();
        interp.eval(&ast).expect("eval failed");
        JOB_RUNTIME
            .get_job(&job_name)
            .expect("get_job failed")
            .expect("job not found")
    }

    #[test]
    fn test_execute_in_worker_scope_isolation() {
        // Locals from one job execution must not leak to parent scope or next job
        with_clean_runtime(|| {
            let def = parse_job_def("job ScopeTest on q { perform() { let leak_test = 999 } }");
            let mut interp = crate::interpreter::Interpreter::new();

            let _ = execute_in_worker(&mut interp, &def, &HashMap::new());
            assert!(
                interp.get_global("leak_test").is_none(),
                "Locals from job execution must not leak to parent scope"
            );

            // Second run — must not see job-1 locals
            let _ = execute_in_worker(&mut interp, &def, &HashMap::new());
            assert!(
                interp.get_global("leak_test").is_none(),
                "Locals from previous job must not leak"
            );
        });
    }

    #[test]
    fn test_execute_in_worker_inherits_parent_scope() {
        // Perform body can read constants defined in the interpreter's parent scope
        with_clean_runtime(|| {
            let def = parse_job_def("job InheritTest on q { perform() { APP_NAME } }");
            let mut interp = crate::interpreter::Interpreter::new();
            interp.define_global(
                "APP_NAME".to_string(),
                crate::interpreter::Value::String("test-app".to_string()),
            );

            let result = execute_in_worker(&mut interp, &def, &HashMap::new());
            match result {
                Ok(crate::interpreter::Value::String(s)) => assert_eq!(s, "test-app"),
                other => panic!("Expected String 'test-app', got {:?}", other),
            }
        });
    }

    #[test]
    fn test_execute_in_worker_params_injected() {
        // Perform parameters from the payload are visible in the body
        with_clean_runtime(|| {
            let def = parse_job_def("job ParamTest on q { perform(user_id) { user_id } }");
            let mut interp = crate::interpreter::Interpreter::new();
            let mut payload = HashMap::new();
            payload.insert(
                "user_id".to_string(),
                crate::interpreter::Value::String("abc-123".to_string()),
            );

            let result = execute_in_worker(&mut interp, &def, &payload);
            match result {
                Ok(crate::interpreter::Value::String(s)) => assert_eq!(s, "abc-123"),
                other => panic!("Expected String 'abc-123', got {:?}", other),
            }
        });
    }

    #[test]
    fn test_execute_in_worker_error_recovery() {
        // An error in the perform body must not corrupt the interpreter
        with_clean_runtime(|| {
            let def = parse_job_def("job ErrorTest on q { perform() { 1 / 0 } }");
            let mut interp = crate::interpreter::Interpreter::new();
            interp.define_global("MARKER".to_string(), crate::interpreter::Value::Int(42));

            let result = execute_in_worker(&mut interp, &def, &HashMap::new());
            assert!(result.is_err(), "Division by zero should fail");

            // Interpreter must remain functional
            assert!(
                interp.get_global("MARKER").is_some(),
                "Interpreter must remain functional after job error"
            );

            // A subsequent job must succeed
            let def2 = parse_job_def("job RecoveryTest on q { perform() { 42 } }");
            let result2 = execute_in_worker(&mut interp, &def2, &HashMap::new());
            assert!(
                result2.is_ok(),
                "Worker should recover and run next job: {:?}",
                result2
            );
        });
    }

    #[test]
    fn test_execute_in_worker_panic_recovery() {
        // A Rust-level panic in the perform body must not corrupt the interpreter.
        // This exercises the catch_unwind + snapshot_env/restore_env path — the error
        // recovery test above only covers ntnt Err (not Rust panic).
        with_clean_runtime(|| {
            // Register a native function that panics
            let mut interp = crate::interpreter::Interpreter::new();
            interp.define_global(
                "trigger_panic".to_string(),
                crate::interpreter::Value::NativeFunction {
                    name: "trigger_panic".to_string(),
                    arity: 0,
                    max_arity: 0,
                    func: |_| panic!("intentional test panic"),
                    requires: None,
                },
            );
            interp.define_global("MARKER".to_string(), crate::interpreter::Value::Int(42));

            let def =
                parse_job_def("job PanicTest on q { perform() { if true { trigger_panic() } } }");

            // Job should fail via panic (caught by catch_unwind)
            let result = execute_in_worker(&mut interp, &def, &HashMap::new());
            assert!(
                result.is_err(),
                "Panic should be caught and returned as Err"
            );
            assert!(
                result.unwrap_err().contains("intentional test panic"),
                "Error message should contain the panic message"
            );

            // Interpreter must remain functional — MARKER accessible, scope at root depth
            assert!(
                interp.get_global("MARKER").is_some(),
                "Interpreter must remain functional after panic"
            );

            // A subsequent normal job must succeed
            let def2 = parse_job_def("job AfterPanic on q { perform() { MARKER } }");
            let result2 = execute_in_worker(&mut interp, &def2, &HashMap::new());
            match result2 {
                Ok(crate::interpreter::Value::Int(42)) => {} // correct
                other => panic!("Expected Int(42) after panic recovery, got {:?}", other),
            }
        });
    }

    #[test]
    fn test_execute_in_worker_panic_does_not_leak_call_depth() {
        // Regression: a Rust panic inside a user function call increments call_depth
        // but skips the decrement. Without reset_call_depth() this accumulates across
        // jobs on a reused interpreter, eventually triggering "Maximum recursion depth
        // exceeded" for unrelated jobs.
        with_clean_runtime(|| {
            let mut interp = crate::interpreter::Interpreter::new();
            // Set a low recursion limit so the leak is detectable quickly
            interp.set_max_recursion_depth(5);

            interp.define_global(
                "trigger_panic".to_string(),
                crate::interpreter::Value::NativeFunction {
                    name: "trigger_panic".to_string(),
                    arity: 0,
                    max_arity: 0,
                    func: |_| panic!("call_depth leak test panic"),
                    requires: None,
                },
            );

            // Job that panics inside a function call — call_depth gets incremented
            // before trigger_panic() and never decremented on panic.
            let panic_def =
                parse_job_def("job DepthLeakPanic on q { perform() { trigger_panic() } }");
            // Job that calls a function successfully — verifies call_depth is still valid
            let normal_def = parse_job_def("job DepthLeakNormal on q { perform() { 1 + 1 } }");

            // Panic 4 times — without the fix this would accumulate depth=4,
            // and the next function call would hit the limit of 5.
            for _ in 0..4 {
                let r = execute_in_worker(&mut interp, &panic_def, &HashMap::new());
                assert!(r.is_err(), "Expected panic job to fail");
            }

            // This must succeed even though we've panicked 4 times.
            // Without reset_call_depth() it would fail with "Maximum recursion depth exceeded".
            let result = execute_in_worker(&mut interp, &normal_def, &HashMap::new());
            assert!(
                result.is_ok(),
                "Job after repeated panics must not hit recursion limit: {:?}",
                result
            );
        });
    }

    #[test]
    fn test_source_file_tracking() {
        with_clean_runtime(|| {
            assert!(JOB_RUNTIME.get_source_file().is_none());
            JOB_RUNTIME.set_source_file("/tmp/test.tnt".to_string());
            assert_eq!(
                JOB_RUNTIME.get_source_file(),
                Some("/tmp/test.tnt".to_string())
            );
        });
    }

    #[test]
    fn test_enqueue_at() {
        with_clean_runtime(|| {
            JOB_RUNTIME
                .register_job(test_job_def("ScheduledJob", "default"))
                .unwrap();

            let module = init();
            let configure_fn = match module.get("configure_queue").unwrap() {
                Value::NativeFunction { func, .. } => func,
                _ => panic!("Expected NativeFunction"),
            };
            let mut opts = HashMap::new();
            opts.insert(
                "store".to_string(),
                Value::String("sqlite::memory:".to_string()),
            );
            configure_fn(&[Value::Map(opts)]).unwrap();

            let enqueue_at_fn = match module.get("enqueue_at").unwrap() {
                Value::NativeFunction { func, .. } => func,
                _ => panic!("Expected NativeFunction"),
            };

            // Use a timestamp far in the future (year ~2096, fits in i64)
            let future_nanos: i64 = 4_000_000_000_000_000_000i64;
            let result = enqueue_at_fn(&[
                Value::String("ScheduledJob".to_string()),
                Value::Int(future_nanos),
                Value::Map(HashMap::new()),
            ])
            .unwrap();

            // Should return Ok(job_id)
            let job_id = match result {
                Value::EnumValue {
                    variant,
                    ref values,
                    ..
                } if variant == "Ok" => match &values[0] {
                    Value::String(s) => s.clone(),
                    _ => panic!("Expected String job ID"),
                },
                _ => panic!("Expected Ok from enqueue_at: {:?}", result),
            };

            // Verify scheduled_at is stored in job data
            let status_fn = match module.get("job_status").unwrap() {
                Value::NativeFunction { func, .. } => func,
                _ => panic!("Expected NativeFunction"),
            };
            let status = status_fn(&[Value::String(job_id)]).unwrap();
            match status {
                Value::EnumValue {
                    variant, values, ..
                } if variant == "Ok" => match &values[0] {
                    Value::Map(data) => {
                        let scheduled_at = match data.get("scheduled_at") {
                            Some(Value::String(s)) => s.clone(),
                            _ => panic!("Expected scheduled_at in job data"),
                        };
                        let expected_ts = format!("{:020}", future_nanos);
                        assert_eq!(scheduled_at, expected_ts);
                        // Status should be "scheduled" for future-dated jobs
                        assert!(
                            matches!(data.get("status"), Some(Value::String(s)) if s == "scheduled")
                        );
                    }
                    _ => panic!("Expected Map"),
                },
                _ => panic!("Expected Ok from job_status"),
            }
        });
    }

    #[test]
    fn test_enqueue_in() {
        with_clean_runtime(|| {
            JOB_RUNTIME
                .register_job(test_job_def("DelayedJob", "default"))
                .unwrap();

            let module = init();
            let configure_fn = match module.get("configure_queue").unwrap() {
                Value::NativeFunction { func, .. } => func,
                _ => panic!("Expected NativeFunction"),
            };
            let mut opts = HashMap::new();
            opts.insert(
                "store".to_string(),
                Value::String("sqlite::memory:".to_string()),
            );
            configure_fn(&[Value::Map(opts)]).unwrap();

            let enqueue_in_fn = match module.get("enqueue_in").unwrap() {
                Value::NativeFunction { func, .. } => func,
                _ => panic!("Expected NativeFunction"),
            };

            let before_nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();

            let result = enqueue_in_fn(&[
                Value::String("DelayedJob".to_string()),
                Value::Int(60), // 60 seconds
                Value::Map(HashMap::new()),
            ])
            .unwrap();

            let job_id = match result {
                Value::EnumValue {
                    variant,
                    ref values,
                    ..
                } if variant == "Ok" => match &values[0] {
                    Value::String(s) => s.clone(),
                    _ => panic!("Expected String job ID"),
                },
                _ => panic!("Expected Ok from enqueue_in: {:?}", result),
            };

            // Verify scheduled_at is at least 60 seconds from before_nanos
            let status_fn = match module.get("job_status").unwrap() {
                Value::NativeFunction { func, .. } => func,
                _ => panic!("Expected NativeFunction"),
            };
            let status = status_fn(&[Value::String(job_id)]).unwrap();
            match status {
                Value::EnumValue {
                    variant, values, ..
                } if variant == "Ok" => match &values[0] {
                    Value::Map(data) => {
                        let scheduled_at_str = match data.get("scheduled_at") {
                            Some(Value::String(s)) => s.clone(),
                            _ => panic!("Expected scheduled_at in job data"),
                        };
                        let scheduled_nanos: u128 = scheduled_at_str
                            .parse()
                            .expect("scheduled_at should be a valid number");
                        let min_expected = before_nanos + 60 * 1_000_000_000;
                        assert!(
                            scheduled_nanos >= min_expected,
                            "scheduled_at {} should be >= {}",
                            scheduled_nanos,
                            min_expected
                        );
                    }
                    _ => panic!("Expected Map"),
                },
                _ => panic!("Expected Ok from job_status"),
            }
        });
    }

    #[test]
    fn test_enqueue_at_type_errors() {
        with_clean_runtime(|| {
            let module = init();
            let enqueue_at_fn = match module.get("enqueue_at").unwrap() {
                Value::NativeFunction { func, .. } => func,
                _ => panic!("Expected NativeFunction"),
            };

            // Wrong arg count
            let r = enqueue_at_fn(&[Value::String("Job".to_string())]);
            assert!(r.is_err());

            // Non-integer timestamp
            let r = enqueue_at_fn(&[
                Value::String("Job".to_string()),
                Value::String("not-a-number".to_string()),
                Value::Map(HashMap::new()),
            ]);
            assert!(r.is_err());
        });
    }

    #[test]
    fn test_enqueue_in_type_errors() {
        with_clean_runtime(|| {
            let module = init();
            let enqueue_in_fn = match module.get("enqueue_in").unwrap() {
                Value::NativeFunction { func, .. } => func,
                _ => panic!("Expected NativeFunction"),
            };

            // Non-integer delay
            let r = enqueue_in_fn(&[
                Value::String("Job".to_string()),
                Value::Float(1.5),
                Value::Map(HashMap::new()),
            ]);
            assert!(r.is_err());

            // Non-map args
            let r = enqueue_in_fn(&[
                Value::String("Job".to_string()),
                Value::Int(10),
                Value::String("not-a-map".to_string()),
            ]);
            assert!(r.is_err());
        });
    }

    #[test]
    fn test_parse_work_opts_defaults() {
        let (poll, concurrency, queues) = parse_work_opts(&[]).unwrap();
        assert_eq!(poll, 1000);
        assert_eq!(concurrency, 1);
        assert!(queues.is_none());
    }

    #[test]
    fn test_parse_work_opts_custom() {
        let mut opts = HashMap::new();
        opts.insert("poll_interval".to_string(), Value::Int(500));
        opts.insert("concurrency".to_string(), Value::Int(4));
        let queues_arr = vec![
            Value::String("emails".to_string()),
            Value::String("payments".to_string()),
        ];
        opts.insert("queues".to_string(), Value::array(queues_arr));

        let (poll, concurrency, queues) = parse_work_opts(&[Value::Map(opts)]).unwrap();
        assert_eq!(poll, 500);
        assert_eq!(concurrency, 4);
        assert_eq!(
            queues,
            Some(vec!["emails".to_string(), "payments".to_string()])
        );
    }

    struct IdleGate {
        idle: std::sync::mpsc::Sender<()>,
        resume: std::sync::mpsc::Receiver<()>,
    }

    thread_local! {
        static IDLE_GATE: RefCell<Option<IdleGate>> = const { RefCell::new(None) };
    }

    /// Hold a gated worker before it waits for more work. It owns no store
    /// lock or lease here, so the test can read committed state uncontended.
    pub(super) fn before_idle() {
        IDLE_GATE.with_borrow(|gate| {
            if let Some(gate) = gate {
                if gate.idle.send(()).is_ok() {
                    // A message resumes this wait; a dropped sender, every wait.
                    let _ = gate.resume.recv();
                }
            }
        });
    }

    /// Runs `worker_loop`, holding it whenever it is about to wait for more
    /// work. It waits after a claim pass that started nothing (or a contended
    /// claim), so by then the outcome of every earlier claim has committed.
    struct IdleWorker {
        cancel: Arc<CancelToken>,
        idle: std::sync::mpsc::Receiver<()>,
        resume: Option<std::sync::mpsc::Sender<()>>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl IdleWorker {
        fn start(band: BandConfig) -> Self {
            Self::start_with_queues(band, None)
        }

        fn start_with_queues(band: BandConfig, queues: Option<Vec<String>>) -> Self {
            let handle = JOB_RUNTIME.get_or_init_kv().unwrap();
            let kv_info = extract_kv_handle_info(&handle).unwrap();
            let cancel = Arc::new(CancelToken::new());
            let token = Arc::clone(&cancel);
            let (idle_tx, idle) = std::sync::mpsc::channel();
            let (resume, held) = std::sync::mpsc::channel();
            let thread = std::thread::spawn(move || {
                CURRENT_CANCEL_TOKEN.with(|cell| *cell.borrow_mut() = Some(token));
                IDLE_GATE.set(Some(IdleGate {
                    idle: idle_tx,
                    resume: held,
                }));
                worker_loop(kv_info, band, queues);
            });
            Self {
                cancel,
                idle,
                resume: Some(resume),
                thread: Some(thread),
            }
        }

        /// Hold the worker at the first wait by which `id` has been handled;
        /// an earlier wait (after a contended claim, say) lets it continue.
        fn wait_idle_after(&self, module: &HashMap<String, Value>, id: &str) {
            let limit = std::time::Instant::now() + crate::system_fixture::HANG_GUARD;
            loop {
                self.idle
                    .recv_timeout(crate::system_fixture::HANG_GUARD)
                    .expect("worker never finished a claim pass");
                let data = job_record(module, id);
                if !matches!(data.get("status"), Some(Value::String(s)) if s == "pending") {
                    return;
                }
                assert!(
                    std::time::Instant::now() < limit,
                    "worker never handled {id}"
                );
                self.resume.as_ref().unwrap().send(()).unwrap();
            }
        }

        /// Hold the worker at the first wait after `id` was written again: its
        /// write ID changes on every requeue or completion. A contended claim
        /// can wait before it reaches the job.
        fn wait_idle_rewritten(
            &self,
            module: &HashMap<String, Value>,
            id: &str,
            before: &HashMap<String, Value>,
        ) -> HashMap<String, Value> {
            let write_id = |data: &HashMap<String, Value>| match data.get("_job_write_id") {
                Some(Value::String(s)) => Some(s.clone()),
                _ => None,
            };
            let limit = std::time::Instant::now() + crate::system_fixture::HANG_GUARD;
            loop {
                self.idle
                    .recv_timeout(crate::system_fixture::HANG_GUARD)
                    .expect("worker never finished a claim pass");
                let data = job_record(module, id);
                if write_id(&data) != write_id(before) {
                    return data;
                }
                assert!(
                    std::time::Instant::now() < limit,
                    "worker never handled {id}"
                );
                self.resume();
            }
        }

        fn resume(&self) {
            self.resume.as_ref().unwrap().send(()).unwrap();
        }

        /// Release each wait for more work until `done` holds. A contended
        /// claim waits before the worker reaches its job.
        fn drive_until(&self, what: &str, mut done: impl FnMut() -> bool) {
            let limit = std::time::Instant::now() + crate::system_fixture::HANG_GUARD;
            while !done() {
                if self.idle.try_recv().is_ok() {
                    self.resume();
                }
                assert!(std::time::Instant::now() < limit, "never {what}");
                std::thread::yield_now();
            }
        }

        /// Cancel before releasing the worker, so its wait returns at once.
        fn stop(mut self) {
            self.cancel.cancel();
            self.resume.take();
            self.thread.take().unwrap().join().unwrap();
        }
    }

    impl Drop for IdleWorker {
        fn drop(&mut self) {
            self.cancel.cancel();
            self.resume.take();
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn job_record(module: &HashMap<String, Value>, id: &str) -> HashMap<String, Value> {
        match get_fn(module, "job_status")(&[Value::String(id.into())]).unwrap() {
            Value::EnumValue {
                variant, values, ..
            } if variant == "Ok" => match &values[0] {
                Value::Map(data) => data.clone(),
                other => panic!("expected job map, got {other:?}"),
            },
            other => panic!("expected Ok from job_status, got {other:?}"),
        }
    }

    fn assert_status(data: &HashMap<String, Value>, expected: &str) {
        assert!(
            matches!(data.get("status"), Some(Value::String(s)) if s == expected),
            "expected {expected}, got {data:?}"
        );
    }

    /// Unclaimed and unattempted, with its own entry still in the ready queue.
    fn assert_still_queued(module: &HashMap<String, Value>, id: &str, status: &str) {
        let data = job_record(module, id);
        assert_status(&data, status);
        assert!(
            matches!(data.get("attempts"), Some(Value::Int(0))),
            "{data:?}"
        );
        let handle = JOB_RUNTIME.get_or_init_kv().unwrap();
        let Some(Value::String(pending)) = data.get("pending_key") else {
            panic!("no pending key: {data:?}")
        };
        assert!(
            matches!(kv::kv_get(&handle, pending).unwrap(), Value::String(owner) if owner == id),
            "queue entry {pending} no longer names {id}"
        );
        let lease = lease_tests::retry_local_busy("queued job inspection", || {
            kv::job_leases::get(&handle, id)
        })
        .unwrap();
        assert!(lease.is_none());
    }

    #[test]
    fn test_worker_loop_end_to_end() {
        with_clean_runtime(|| {
            // Register a job with an empty perform body (returns Unit on success)
            JOB_RUNTIME
                .register_job(test_job_def("E2EJob", "default"))
                .unwrap();

            // Configure in-memory SQLite
            let module = init();
            let configure_fn = match module.get("configure_queue").unwrap() {
                Value::NativeFunction { func, .. } => func,
                _ => panic!("Expected NativeFunction"),
            };
            let mut opts = HashMap::new();
            opts.insert(
                "store".to_string(),
                Value::String("sqlite::memory:".to_string()),
            );
            configure_fn(&[Value::Map(opts)]).unwrap();

            // Enqueue a job
            let enqueue_fn = match module.get("enqueue").unwrap() {
                Value::NativeFunction { func, .. } => func,
                _ => panic!("Expected NativeFunction"),
            };
            let result = enqueue_fn(&[
                Value::String("E2EJob".to_string()),
                Value::Map(HashMap::new()),
            ])
            .unwrap();
            let job_id = match result {
                Value::EnumValue { values, .. } => match &values[0] {
                    Value::String(s) => s.clone(),
                    _ => panic!("Expected string ID"),
                },
                _ => panic!("Expected Ok"),
            };

            // The worker waits for more work only between claim passes, so
            // once it has handled this job, the job's final state has committed.
            let worker = IdleWorker::start(BandConfig {
                name: "test".to_string(),
                min_priority: 0,
                max_priority: 99,
                concurrency: 1,
                poll_interval_ms: 50,
            });
            worker.wait_idle_after(&module, &job_id);
            let data = job_record(&module, &job_id);
            assert_status(&data, "completed");
            assert!(data.contains_key("completed_at"));
            worker.stop();
            assert_status(&job_record(&module, &job_id), "completed");
        });
    }

    #[test]
    fn test_enqueue_at_rejects_negative_timestamp() {
        with_clean_runtime(|| {
            JOB_RUNTIME
                .register_job(test_job_def("NegTsJob", "default"))
                .unwrap();
            let module = init();
            let enqueue_at_fn = match module.get("enqueue_at").unwrap() {
                Value::NativeFunction { func, .. } => func,
                _ => panic!("Expected NativeFunction"),
            };
            let result = enqueue_at_fn(&[
                Value::String("NegTsJob".to_string()),
                Value::Int(-1),
                Value::Map(HashMap::new()),
            ]);
            assert!(result.is_err());
            let err = format!("{}", result.unwrap_err());
            assert!(err.contains("non-negative"));
        });
    }

    // -----------------------------------------------------------------------
    // Testing mode / DX helpers
    // -----------------------------------------------------------------------

    fn get_fn<'a>(module: &'a HashMap<String, Value>, name: &str) -> fn(&[Value]) -> Result<Value> {
        match module.get(name).unwrap() {
            Value::NativeFunction { func, .. } => *func,
            _ => panic!("Expected NativeFunction for {}", name),
        }
    }

    fn batch_id_from_handle(handle: &Value) -> String {
        match handle {
            Value::Map(m) => match m.get("_batch_id") {
                Some(Value::String(s)) => s.clone(),
                _ => panic!("no _batch_id"),
            },
            _ => panic!("not a map"),
        }
    }

    fn setup_memory_kv() {
        let module = init();
        let configure_fn = get_fn(&module, "configure_queue");
        let mut opts = HashMap::new();
        opts.insert(
            "store".to_string(),
            Value::String("sqlite::memory:".to_string()),
        );
        configure_fn(&[Value::Map(opts)]).unwrap();
    }

    fn activate_testing_mode(module: &HashMap<String, Value>) {
        let configure_fn = get_fn(module, "configure_queue");
        let mut opts = HashMap::new();
        opts.insert("mode".to_string(), Value::String("testing".to_string()));
        configure_fn(&[Value::Map(opts)]).unwrap();
    }

    #[test]
    fn test_testing_mode_activation() {
        with_clean_runtime(|| {
            JOB_RUNTIME
                .register_job(test_job_def("TmJob", "default"))
                .unwrap();
            let module = init();
            activate_testing_mode(&module);

            // Enqueue should go to test queue, not KV
            let enqueue_fn = get_fn(&module, "enqueue");
            let result = enqueue_fn(&[
                Value::String("TmJob".to_string()),
                Value::Map(HashMap::new()),
            ])
            .unwrap();

            assert!(
                matches!(result, Value::EnumValue { ref variant, .. } if variant == "Ok"),
                "Expected Ok from enqueue in testing mode"
            );

            // Verify it ended up in test_queue
            let tq = JOB_RUNTIME.test_queue.lock().unwrap();
            let queue = &tq.as_ref().unwrap().jobs;
            assert_eq!(queue.len(), 1);
            assert_eq!(queue[0].job_type, "TmJob");
        });
    }

    #[test]
    fn test_assert_enqueued_found() {
        with_clean_runtime(|| {
            JOB_RUNTIME
                .register_job(test_job_def("AeJob", "default"))
                .unwrap();
            let module = init();
            activate_testing_mode(&module);

            let enqueue_fn = get_fn(&module, "enqueue");
            enqueue_fn(&[
                Value::String("AeJob".to_string()),
                Value::Map(HashMap::new()),
            ])
            .unwrap();

            let assert_fn = get_fn(&module, "assert_enqueued");
            let result = assert_fn(&[Value::String("AeJob".to_string())]).unwrap();
            assert!(
                matches!(result, Value::EnumValue { ref variant, .. } if variant == "Ok"),
                "assert_enqueued should succeed"
            );
        });
    }

    #[test]
    fn test_assert_enqueued_partial_match() {
        with_clean_runtime(|| {
            JOB_RUNTIME
                .register_job(test_job_def("EmailJob2", "emails"))
                .unwrap();
            let module = init();
            activate_testing_mode(&module);

            let enqueue_fn = get_fn(&module, "enqueue");
            let mut payload = HashMap::new();
            payload.insert(
                "to".to_string(),
                Value::String("alice@example.com".to_string()),
            );
            payload.insert("subject".to_string(), Value::String("Hello".to_string()));
            enqueue_fn(&[Value::String("EmailJob2".to_string()), Value::Map(payload)]).unwrap();

            let assert_fn = get_fn(&module, "assert_enqueued");

            // Partial match: only check "to"
            let mut expected = HashMap::new();
            expected.insert(
                "to".to_string(),
                Value::String("alice@example.com".to_string()),
            );
            let result =
                assert_fn(&[Value::String("EmailJob2".to_string()), Value::Map(expected)]).unwrap();
            assert!(
                matches!(result, Value::EnumValue { ref variant, .. } if variant == "Ok"),
                "Partial match should succeed"
            );
        });
    }

    #[test]
    fn test_assert_enqueued_not_found() {
        with_clean_runtime(|| {
            let module = init();
            activate_testing_mode(&module);

            let assert_fn = get_fn(&module, "assert_enqueued");
            let result = assert_fn(&[Value::String("MissingJob".to_string())]);
            assert!(
                result.is_err(),
                "assert_enqueued should fail when not found"
            );
            let err = format!("{}", result.unwrap_err());
            assert!(err.contains("MissingJob"), "Error should mention job name");
        });
    }

    #[test]
    fn test_assert_not_enqueued_pass() {
        with_clean_runtime(|| {
            let module = init();
            activate_testing_mode(&module);

            let assert_fn = get_fn(&module, "assert_not_enqueued");
            let result = assert_fn(&[Value::String("NeverEnqueued".to_string())]).unwrap();
            assert!(
                matches!(result, Value::EnumValue { ref variant, .. } if variant == "Ok"),
                "assert_not_enqueued should succeed when nothing enqueued"
            );
        });
    }

    #[test]
    fn test_assert_not_enqueued_fail() {
        with_clean_runtime(|| {
            JOB_RUNTIME
                .register_job(test_job_def("AnJob", "default"))
                .unwrap();
            let module = init();
            activate_testing_mode(&module);

            let enqueue_fn = get_fn(&module, "enqueue");
            enqueue_fn(&[
                Value::String("AnJob".to_string()),
                Value::Map(HashMap::new()),
            ])
            .unwrap();

            let assert_fn = get_fn(&module, "assert_not_enqueued");
            let result = assert_fn(&[Value::String("AnJob".to_string())]);
            assert!(
                result.is_err(),
                "assert_not_enqueued should fail when job is found"
            );
            let err = format!("{}", result.unwrap_err());
            assert!(err.contains("AnJob"));
        });
    }

    #[test]
    fn test_drain_jobs() {
        with_clean_runtime(|| {
            // Register a job with empty perform body
            JOB_RUNTIME
                .register_job(test_job_def("DrainJob", "default"))
                .unwrap();
            let module = init();
            activate_testing_mode(&module);

            let enqueue_fn = get_fn(&module, "enqueue");
            enqueue_fn(&[
                Value::String("DrainJob".to_string()),
                Value::Map(HashMap::new()),
            ])
            .unwrap();
            enqueue_fn(&[
                Value::String("DrainJob".to_string()),
                Value::Map(HashMap::new()),
            ])
            .unwrap();

            let drain_fn = get_fn(&module, "drain_jobs");
            let result = drain_fn(&[]).unwrap();

            match result {
                Value::EnumValue {
                    ref variant,
                    ref values,
                    ..
                } if variant == "Ok" => {
                    assert!(
                        matches!(values[0], Value::Int(2)),
                        "Should drain 2 jobs, got {:?}",
                        values[0]
                    );
                }
                _ => panic!("Expected Ok(2) from drain_jobs"),
            }

            // Queue should now be empty
            let tq = JOB_RUNTIME.test_queue.lock().unwrap();
            assert!(
                tq.as_ref().unwrap().jobs.is_empty(),
                "Queue should be empty after drain"
            );
        });
    }

    #[test]
    fn test_clear_jobs() {
        with_clean_runtime(|| {
            JOB_RUNTIME
                .register_job(test_job_def("ClearJob", "default"))
                .unwrap();
            let module = init();
            activate_testing_mode(&module);

            let enqueue_fn = get_fn(&module, "enqueue");
            enqueue_fn(&[
                Value::String("ClearJob".to_string()),
                Value::Map(HashMap::new()),
            ])
            .unwrap();

            // Verify something is in the queue
            {
                let tq = JOB_RUNTIME.test_queue.lock().unwrap();
                assert_eq!(tq.as_ref().unwrap().jobs.len(), 1);
            }

            let clear_fn = get_fn(&module, "clear_jobs");
            let result = clear_fn(&[]).unwrap();
            assert!(
                matches!(result, Value::EnumValue { ref variant, .. } if variant == "Ok"),
                "clear_jobs should return Ok"
            );

            // Queue should be empty
            let tq = JOB_RUNTIME.test_queue.lock().unwrap();
            assert!(
                tq.as_ref().unwrap().jobs.is_empty(),
                "Queue should be empty after clear"
            );
        });
    }

    // -----------------------------------------------------------------------
    // Dedup tests
    // -----------------------------------------------------------------------

    fn test_job_def_with_unique(name: &str, queue: &str, unique_secs: i64) -> JobDefinition {
        let mut options = HashMap::new();
        options.insert("unique".to_string(), JobOptionValue::Int(unique_secs));
        test_job_def_with_opts(name, queue, options)
    }

    fn configure_in_memory(module: &HashMap<String, Value>) {
        let configure_fn = get_fn(module, "configure_queue");
        let mut opts = HashMap::new();
        opts.insert(
            "store".to_string(),
            Value::String("sqlite::memory:".to_string()),
        );
        configure_fn(&[Value::Map(opts)]).unwrap();
    }

    fn enqueue_job(
        module: &HashMap<String, Value>,
        job_name: &str,
        payload: HashMap<String, Value>,
    ) -> String {
        let enqueue_fn = get_fn(module, "enqueue");
        let result =
            enqueue_fn(&[Value::String(job_name.to_string()), Value::Map(payload)]).unwrap();
        match result {
            Value::EnumValue {
                ref variant,
                ref values,
                ..
            } if variant == "Ok" => match &values[0] {
                Value::String(s) => s.clone(),
                _ => panic!("Expected string job ID in Ok variant"),
            },
            Value::EnumValue {
                variant, values, ..
            } => {
                panic!("Expected Ok from enqueue, got {}: {:?}", variant, values)
            }
            _ => panic!("Expected EnumValue from enqueue"),
        }
    }

    /// Two enqueues of the same job with the same payload should return the same ID.
    #[test]
    fn test_dedup_same_payload() {
        with_clean_runtime(|| {
            JOB_RUNTIME
                .register_job(test_job_def_with_unique("DedupJob", "default", 3600))
                .unwrap();
            let module = init();
            configure_in_memory(&module);

            let mut payload = HashMap::new();
            payload.insert("key".to_string(), Value::String("value".to_string()));

            let id1 = enqueue_job(&module, "DedupJob", payload.clone());
            let id2 = enqueue_job(&module, "DedupJob", payload.clone());

            assert_eq!(id1, id2, "Same payload should return same job ID (dedup)");
        });
    }

    /// Two enqueues with different payloads should return different IDs.
    #[test]
    fn test_dedup_different_payload() {
        with_clean_runtime(|| {
            JOB_RUNTIME
                .register_job(test_job_def_with_unique("DedupJobDiff", "default", 3600))
                .unwrap();
            let module = init();
            configure_in_memory(&module);

            let mut payload1 = HashMap::new();
            payload1.insert("key".to_string(), Value::String("value1".to_string()));
            let mut payload2 = HashMap::new();
            payload2.insert("key".to_string(), Value::String("value2".to_string()));

            let id1 = enqueue_job(&module, "DedupJobDiff", payload1);
            let id2 = enqueue_job(&module, "DedupJobDiff", payload2);

            assert_ne!(
                id1, id2,
                "Different payloads should produce different job IDs"
            );
        });
    }

    /// Jobs without `unique` option should always get new IDs.
    #[test]
    fn test_no_dedup_without_unique() {
        with_clean_runtime(|| {
            JOB_RUNTIME
                .register_job(test_job_def("NoDedupJob", "default"))
                .unwrap();
            let module = init();
            configure_in_memory(&module);

            let id1 = enqueue_job(&module, "NoDedupJob", HashMap::new());
            let id2 = enqueue_job(&module, "NoDedupJob", HashMap::new());

            assert_ne!(
                id1, id2,
                "Without unique option, two enqueues should get different IDs"
            );
        });
    }

    /// Dedup key should be cleared when a job is cancelled, allowing re-enqueue.
    #[test]
    fn test_dedup_cleared_on_cancel() {
        with_clean_runtime(|| {
            JOB_RUNTIME
                .register_job(test_job_def_with_unique("DedupCancelJob", "default", 3600))
                .unwrap();
            let module = init();
            configure_in_memory(&module);

            let mut payload = HashMap::new();
            payload.insert("task".to_string(), Value::String("send".to_string()));

            let id1 = enqueue_job(&module, "DedupCancelJob", payload.clone());

            // Cancel the job
            let cancel_fn = get_fn(&module, "cancel_job");
            let result = cancel_fn(&[Value::String(id1.clone())]).unwrap();
            assert!(
                matches!(result, Value::EnumValue { ref variant, .. } if variant == "Ok"),
                "Cancel should succeed"
            );

            // Re-enqueue — should get a new ID since dedup key was cleared
            let id2 = enqueue_job(&module, "DedupCancelJob", payload.clone());
            assert_ne!(id1, id2, "After cancel, re-enqueue should get a new job ID");
        });
    }

    #[test]
    fn death_releases_its_unique_reservation_at_commit() {
        with_clean_runtime(|| {
            JOB_RUNTIME
                .register_job(test_job_def_with_unique(
                    "DedupTerminalJob",
                    "default",
                    3600,
                ))
                .unwrap();
            let module = init();
            configure_in_memory(&module);

            let mut payload = HashMap::new();
            payload.insert("msg".to_string(), Value::String("hello".to_string()));

            // Enqueue first
            let id1 = enqueue_job(&module, "DedupTerminalJob", payload.clone());

            let kv_handle = JOB_RUNTIME.get_or_init_kv().unwrap();
            let data_key = format!("jobs:data:{id1}");
            let current = kv::conditional::read(&kv_handle, &data_key)
                .unwrap()
                .unwrap();
            let Value::Map(mut data) = current.value() else {
                panic!()
            };
            let Value::String(key) = data["dedup_key"].clone() else {
                panic!()
            };
            data.insert("status".into(), Value::String("dead".into()));
            let death = history::Prepared::new(&kv_handle, &data_key, Some(current), data).unwrap();
            assert!(death.apply(&kv_handle).unwrap());
            assert!(matches!(kv::kv_get(&kv_handle, &key).unwrap(), Value::Unit));
            let id2 = enqueue_job(&module, "DedupTerminalJob", payload);
            assert_ne!(id1, id2);
        });
    }

    #[test]
    fn test_scheduled_job_not_claimed_by_worker() {
        scheduled_job_does_not_block_due_work(false);
    }

    #[test]
    fn old_retry_with_an_early_key_does_not_block_due_work() {
        scheduled_job_does_not_block_due_work(true);
    }

    fn scheduled_job_does_not_block_due_work(legacy_retry: bool) {
        with_clean_runtime(|| {
            // The scheduled key sorts first even though the other job is due.
            JOB_RUNTIME
                .register_job(test_job_def_with_opts(
                    "FutureJob",
                    "default",
                    HashMap::from([("priority".into(), JobOptionValue::Int(10))]),
                ))
                .unwrap();

            // Configure in-memory SQLite
            let module = init();
            let configure_fn = match module.get("configure_queue").unwrap() {
                Value::NativeFunction { func, .. } => func,
                _ => panic!("Expected NativeFunction"),
            };
            let mut opts = HashMap::new();
            opts.insert(
                "store".to_string(),
                Value::String("sqlite::memory:".to_string()),
            );
            configure_fn(&[Value::Map(opts)]).unwrap();

            // Enqueue a job far in the future (year 2099)
            let enqueue_at_fn = match module.get("enqueue_at").unwrap() {
                Value::NativeFunction { func, .. } => func,
                _ => panic!("Expected NativeFunction"),
            };
            let future_ts: i64 = 4_102_444_800_000_000_000; // ~2099
            let result = enqueue_at_fn(&[
                Value::String("FutureJob".to_string()),
                Value::Int(future_ts),
                Value::Map(HashMap::new()),
            ])
            .unwrap();
            let job_id = match result {
                Value::EnumValue { values, .. } => match &values[0] {
                    Value::String(s) => s.clone(),
                    _ => panic!("Expected string ID"),
                },
                _ => panic!("Expected Ok"),
            };

            // A pre-upgrade manual retry kept scheduled_at but replaced the
            // pending key with an immediate one. Recreate the persisted pair.
            if legacy_retry {
                let handle = JOB_RUNTIME.get_or_init_kv().unwrap();
                let mut data = job_record(&module, &job_id);
                let key = format!("jobs:pending:10:00000000000000000000:{job_id}");
                let Some(Value::String(old)) =
                    data.insert("pending_key".into(), Value::String(key.clone()))
                else {
                    panic!()
                };
                data.insert("status".into(), Value::String("pending".into()));
                kv::kv_del(&handle, &old).unwrap();
                kv::kv_set(&handle, &key, &Value::String(job_id.clone()), None).unwrap();
                kv::kv_set(
                    &handle,
                    &format!("jobs:data:{job_id}"),
                    &Value::Map(data),
                    None,
                )
                .unwrap();
            }

            // A single worker must reach priority 50 without claiming priority 10.
            JOB_RUNTIME
                .register_job(test_job_def("DueJob", "default"))
                .unwrap();
            let control = enqueue_job(&module, "DueJob", HashMap::new());

            let worker = IdleWorker::start(BandConfig {
                name: "test".to_string(),
                min_priority: 0,
                max_priority: 99,
                concurrency: 1,
                poll_interval_ms: 50,
            });
            worker.wait_idle_after(&module, &control);
            assert_status(&job_record(&module, &control), "completed");
            let expected = if legacy_retry { "pending" } else { "scheduled" };
            assert_still_queued(&module, &job_id, expected);
            worker.stop();
            assert_still_queued(&module, &job_id, expected);
            let expected_key = format!("jobs:pending:10:s{future_ts:020}:{job_id}");
            assert!(
                matches!(job_record(&module, &job_id).get("pending_key"), Some(Value::String(k)) if k == &expected_key)
            );
        });
    }

    #[test]
    fn test_enqueue_batch_basic() {
        with_clean_runtime(|| {
            JOB_RUNTIME
                .register_job(test_job_def("BatchJob", "default"))
                .unwrap();
            setup_memory_kv();

            let module = init();
            let batch_fn = get_fn(&module, "enqueue_batch");

            let items = vec![
                Value::Map({
                    let mut m = HashMap::new();
                    m.insert(
                        "to".to_string(),
                        Value::String("alice@test.com".to_string()),
                    );
                    m
                }),
                Value::Map({
                    let mut m = HashMap::new();
                    m.insert("to".to_string(), Value::String("bob@test.com".to_string()));
                    m
                }),
                Value::Map({
                    let mut m = HashMap::new();
                    m.insert(
                        "to".to_string(),
                        Value::String("carol@test.com".to_string()),
                    );
                    m
                }),
            ];

            let result =
                batch_fn(&[Value::String("BatchJob".to_string()), Value::array(items)]).unwrap();

            match result {
                Value::EnumValue {
                    ref variant,
                    ref values,
                    ..
                } if variant == "Ok" => match &values[0] {
                    Value::Array(ids) => {
                        assert_eq!(ids.len(), 3, "Should create 3 jobs");
                        // All IDs should be unique strings
                        let id_strs: Vec<String> = ids
                            .iter()
                            .map(|v| match v {
                                Value::String(s) => s.clone(),
                                _ => panic!("Expected string ID"),
                            })
                            .collect();
                        assert_ne!(id_strs[0], id_strs[1]);
                        assert_ne!(id_strs[1], id_strs[2]);
                        assert_ne!(id_strs[0], id_strs[2]);
                    }
                    _ => panic!("Expected Array in Ok"),
                },
                _ => panic!("Expected Ok from enqueue_batch: {:?}", result),
            }
        });
    }

    #[test]
    fn test_enqueue_batch_empty() {
        with_clean_runtime(|| {
            JOB_RUNTIME
                .register_job(test_job_def("BatchEmpty", "default"))
                .unwrap();
            setup_memory_kv();

            let module = init();
            let batch_fn = get_fn(&module, "enqueue_batch");

            let result = batch_fn(&[
                Value::String("BatchEmpty".to_string()),
                Value::array(vec![]),
            ])
            .unwrap();

            match result {
                Value::EnumValue {
                    ref variant,
                    ref values,
                    ..
                } if variant == "Ok" => match &values[0] {
                    Value::Array(ids) => assert!(ids.is_empty(), "Empty input → empty output"),
                    _ => panic!("Expected Array"),
                },
                _ => panic!("Expected Ok"),
            }
        });
    }

    #[test]
    fn test_enqueue_batch_unregistered() {
        with_clean_runtime(|| {
            setup_memory_kv();

            let module = init();
            let batch_fn = get_fn(&module, "enqueue_batch");

            let result = batch_fn(&[
                Value::String("NoSuchJob".to_string()),
                Value::array(vec![Value::Map(HashMap::new())]),
            ]);
            assert!(result.is_err(), "Unregistered job should error");
            let err = format!("{}", result.unwrap_err());
            assert!(err.contains("not registered"));
        });
    }

    #[test]
    fn test_enqueue_batch_bad_item() {
        with_clean_runtime(|| {
            JOB_RUNTIME
                .register_job(test_job_def("BatchBad", "default"))
                .unwrap();
            setup_memory_kv();

            let module = init();
            let batch_fn = get_fn(&module, "enqueue_batch");

            // Second item is a string, not a map
            let result = batch_fn(&[
                Value::String("BatchBad".to_string()),
                Value::array(vec![
                    Value::Map(HashMap::new()),
                    Value::String("not a map".to_string()),
                ]),
            ]);
            assert!(result.is_err(), "Non-map item should error");
            let err = format!("{}", result.unwrap_err());
            assert!(err.contains("args[1]"), "Error should identify index");
        });
    }

    #[test]
    fn test_enqueue_batch_test_mode() {
        with_clean_runtime(|| {
            JOB_RUNTIME
                .register_job(test_job_def("BatchTest", "default"))
                .unwrap();

            // Enable test mode
            let module = init();
            let configure_fn = get_fn(&module, "configure_queue");
            let mut opts = HashMap::new();
            opts.insert("mode".to_string(), Value::String("testing".to_string()));
            configure_fn(&[Value::Map(opts)]).unwrap();

            let batch_fn = get_fn(&module, "enqueue_batch");
            let items = vec![Value::Map(HashMap::new()), Value::Map(HashMap::new())];
            batch_fn(&[Value::String("BatchTest".to_string()), Value::array(items)]).unwrap();

            // Check test queue has 2 items
            let tq = JOB_RUNTIME.test_queue.lock().unwrap();
            assert_eq!(
                tq.as_ref().unwrap().jobs.len(),
                2,
                "Test queue should have 2 items"
            );
        });
    }

    #[test]
    fn test_enqueue_batch_dedup() {
        with_clean_runtime(|| {
            let mut opts = HashMap::new();
            opts.insert("unique".to_string(), JobOptionValue::Int(3600));
            JOB_RUNTIME
                .register_job(test_job_def_with_opts("BatchDedupJob", "default", opts))
                .unwrap();
            setup_memory_kv();

            let module = init();
            let batch_fn = get_fn(&module, "enqueue_batch");

            // Two identical payloads — dedup should return same ID for both
            let same_payload = || {
                let mut m = HashMap::new();
                m.insert(
                    "email".to_string(),
                    Value::String("alice@test.com".to_string()),
                );
                Value::Map(m)
            };

            let result = batch_fn(&[
                Value::String("BatchDedupJob".to_string()),
                Value::array(vec![same_payload(), same_payload()]),
            ])
            .unwrap();

            match result {
                Value::EnumValue {
                    ref variant,
                    ref values,
                    ..
                } if variant == "Ok" => match &values[0] {
                    Value::Array(ids) => {
                        assert_eq!(ids.len(), 2, "Should return 2 IDs");
                        let id0 = match &ids[0] {
                            Value::String(s) => s.clone(),
                            _ => panic!("Expected string"),
                        };
                        let id1 = match &ids[1] {
                            Value::String(s) => s.clone(),
                            _ => panic!("Expected string"),
                        };
                        assert_eq!(
                            id0, id1,
                            "Identical payloads with unique should return same ID (deduped)"
                        );
                    }
                    _ => panic!("Expected Array"),
                },
                _ => panic!("Expected Ok"),
            }
        });
    }

    // -----------------------------------------------------------------------
    // DD-037: Priority Queues + Atomic Dedup
    // -----------------------------------------------------------------------

    /// Lower priority numbers produce lexicographically earlier pending keys.
    #[test]
    fn test_priority_key_ordering_lexicographic() {
        let k_critical = format!(
            "jobs:pending:{:02}:{}:{}",
            5u8, "01000000000000000001", "id1"
        );
        let k_high = format!(
            "jobs:pending:{:02}:{}:{}",
            25u8, "01000000000000000001", "id2"
        );
        let k_normal = format!(
            "jobs:pending:{:02}:{}:{}",
            50u8, "01000000000000000001", "id3"
        );
        let k_low = format!(
            "jobs:pending:{:02}:{}:{}",
            85u8, "01000000000000000001", "id4"
        );

        assert!(k_critical < k_high, "critical < high");
        assert!(k_high < k_normal, "high < normal");
        assert!(k_normal < k_low, "normal < low");
    }

    /// Two jobs at the same priority sort FIFO by timestamp.
    #[test]
    fn test_priority_fifo_within_band() {
        let k_first = format!(
            "jobs:pending:{:02}:{}:{}",
            50u8, "01000000000000000001", "id1"
        );
        let k_second = format!(
            "jobs:pending:{:02}:{}:{}",
            50u8, "01000000000000000002", "id2"
        );
        assert!(
            k_first < k_second,
            "earlier timestamp = higher priority within band"
        );
    }

    /// Named priority strings resolve to the expected numeric values.
    #[test]
    fn test_priority_named_values() {
        with_clean_runtime(|| {
            let make_job = |name: &str, priority: &str| -> JobDefinition {
                let mut opts = HashMap::new();
                opts.insert(
                    "priority".to_string(),
                    JobOptionValue::String(priority.to_string()),
                );
                JobDefinition {
                    name: name.to_string(),
                    queue: "default".to_string(),
                    perform_params: vec![],
                    perform_contract: None,
                    perform_body: Block { statements: vec![] },
                    on_failure: None,
                    options: opts,
                }
            };

            let module = init();
            configure_in_memory(&module);

            for (name, priority_str, expected_num) in &[
                ("PnCritical", "critical", 5i64),
                ("PnHigh", "high", 25i64),
                ("PnNormal", "normal", 50i64),
                ("PnLow", "low", 85i64),
            ] {
                JOB_RUNTIME
                    .register_job(make_job(name, priority_str))
                    .unwrap();
                let id = enqueue_job(&module, name, HashMap::new());
                let kv = JOB_RUNTIME.get_or_init_kv().unwrap();
                let data_key = format!("jobs:data:{}", id);
                match kv::kv_get(&kv, &data_key).unwrap() {
                    Value::Map(data) => {
                        assert!(
                            matches!(data.get("priority"), Some(Value::Int(n)) if *n == *expected_num),
                            "priority for {} should be {}, got {:?}",
                            priority_str,
                            expected_num,
                            data.get("priority")
                        );
                    }
                    _ => panic!("Expected Map for job data"),
                }
            }
        });
    }

    /// Numeric priority 0-99 is stored verbatim in job data.
    #[test]
    fn test_priority_numeric_stored_in_job_data() {
        with_clean_runtime(|| {
            let mut opts = HashMap::new();
            opts.insert("priority".to_string(), JobOptionValue::Int(7));
            let def = JobDefinition {
                name: "NumPrioJob".to_string(),
                queue: "default".to_string(),
                perform_params: vec![],
                perform_contract: None,
                perform_body: Block { statements: vec![] },
                on_failure: None,
                options: opts,
            };
            JOB_RUNTIME.register_job(def).unwrap();

            let module = init();
            configure_in_memory(&module);
            let id = enqueue_job(&module, "NumPrioJob", HashMap::new());

            let kv = JOB_RUNTIME.get_or_init_kv().unwrap();
            let data_key = format!("jobs:data:{}", id);
            match kv::kv_get(&kv, &data_key).unwrap() {
                Value::Map(data) => {
                    assert!(
                        matches!(data.get("priority"), Some(Value::Int(7))),
                        "priority should be 7"
                    );
                    assert!(
                        matches!(data.get("band"), Some(Value::String(s)) if s == "critical"),
                        "band should be 'critical'"
                    );
                }
                _ => panic!("Expected Map"),
            }
        });
    }

    /// Priority out of range (> 99) returns an error.
    #[test]
    fn test_priority_out_of_range_error() {
        with_clean_runtime(|| {
            let mut opts = HashMap::new();
            opts.insert("priority".to_string(), JobOptionValue::Int(100));
            let def = JobDefinition {
                name: "BadPrioJob".to_string(),
                queue: "default".to_string(),
                perform_params: vec![],
                perform_contract: None,
                perform_body: Block { statements: vec![] },
                on_failure: None,
                options: opts,
            };
            JOB_RUNTIME.register_job(def).unwrap();
            let module = init();
            configure_in_memory(&module);

            let enqueue_fn = get_fn(&module, "enqueue");
            let result = enqueue_fn(&[
                Value::String("BadPrioJob".to_string()),
                Value::Map(HashMap::new()),
            ]);
            assert!(result.is_err(), "Priority 100 should be rejected");
        });
    }

    /// Unknown named priority returns an error mentioning the name.
    #[test]
    fn test_priority_unknown_named_error() {
        with_clean_runtime(|| {
            let mut opts = HashMap::new();
            opts.insert(
                "priority".to_string(),
                JobOptionValue::String("urgent".to_string()),
            );
            let def = JobDefinition {
                name: "UnknownPrioJob".to_string(),
                queue: "default".to_string(),
                perform_params: vec![],
                perform_contract: None,
                perform_body: Block { statements: vec![] },
                on_failure: None,
                options: opts,
            };
            JOB_RUNTIME.register_job(def).unwrap();
            let module = init();
            configure_in_memory(&module);

            let enqueue_fn = get_fn(&module, "enqueue");
            let result = enqueue_fn(&[
                Value::String("UnknownPrioJob".to_string()),
                Value::Map(HashMap::new()),
            ]);
            assert!(result.is_err(), "Unknown priority name should be rejected");
            let err = format!("{}", result.unwrap_err());
            assert!(
                err.contains("Unknown priority"),
                "Error should mention unknown priority"
            );
        });
    }

    /// Band name in job data should reflect the actual priority range.
    #[test]
    fn test_band_name_derived_from_priority() {
        let cases: &[(u8, &str)] = &[
            (0, "critical"),
            (5, "critical"),
            (9, "critical"),
            (10, "high"),
            (39, "high"),
            (40, "normal"),
            (69, "normal"),
            (70, "low"),
            (99, "low"),
        ];
        for (priority, expected_band) in cases {
            let band_name = if *priority <= 9 {
                "critical"
            } else if *priority <= 39 {
                "high"
            } else if *priority <= 69 {
                "normal"
            } else {
                "low"
            };
            assert_eq!(
                band_name, *expected_band,
                "Priority {} should be in band '{}'",
                priority, expected_band
            );
        }
    }

    /// BandConfig floor_key starts with the min_priority prefix.
    #[test]
    fn test_band_config_floor_key_prefix() {
        let band = BandConfig {
            name: "critical".to_string(),
            min_priority: 0,
            max_priority: 9,
            concurrency: 4,
            poll_interval_ms: 200,
        };
        assert!(
            band.floor_key().starts_with("jobs:pending:00:"),
            "floor should start with 00 prefix"
        );
        assert!(
            band.ceiling_key().starts_with("jobs:pending:09:"),
            "ceiling should start with 09 prefix"
        );
    }

    /// parse_band_config rejects min_priority > max_priority.
    #[test]
    fn test_parse_band_config_min_gt_max() {
        let mut m = HashMap::new();
        m.insert("name".to_string(), Value::String("bad".to_string()));
        m.insert("min_priority".to_string(), Value::Int(50));
        m.insert("max_priority".to_string(), Value::Int(10));
        m.insert("concurrency".to_string(), Value::Int(1));
        let result = parse_band_config(&m);
        assert!(result.is_err(), "min > max should be rejected");
    }

    /// parse_band_config rejects concurrency < 1.
    #[test]
    fn test_parse_band_config_zero_concurrency() {
        let mut m = HashMap::new();
        m.insert("name".to_string(), Value::String("bad".to_string()));
        m.insert("min_priority".to_string(), Value::Int(0));
        m.insert("max_priority".to_string(), Value::Int(99));
        m.insert("concurrency".to_string(), Value::Int(0));
        let result = parse_band_config(&m);
        assert!(result.is_err(), "concurrency 0 should be rejected");
    }

    /// parse_band_config rejects poll_interval < 1.
    #[test]
    fn test_parse_band_config_zero_poll_interval() {
        let mut m = HashMap::new();
        m.insert("name".to_string(), Value::String("bad".to_string()));
        m.insert("min_priority".to_string(), Value::Int(0));
        m.insert("max_priority".to_string(), Value::Int(99));
        m.insert("concurrency".to_string(), Value::Int(1));
        m.insert("poll_interval".to_string(), Value::Int(0));
        let result = parse_band_config(&m);
        assert!(result.is_err(), "poll_interval 0 should be rejected");
    }

    /// validate_bands rejects overlapping priority ranges.
    #[test]
    fn test_validate_bands_overlap() {
        let bands = vec![
            BandConfig {
                name: "a".to_string(),
                min_priority: 0,
                max_priority: 49,
                concurrency: 1,
                poll_interval_ms: 1000,
            },
            BandConfig {
                name: "b".to_string(),
                min_priority: 40,
                max_priority: 99,
                concurrency: 1,
                poll_interval_ms: 1000,
            },
        ];
        let result = validate_bands(&bands);
        assert!(result.is_err(), "Overlapping bands should be rejected");
        let err = format!("{}", result.unwrap_err());
        assert!(err.contains("overlap"), "Error should mention overlap");
    }

    /// validate_bands rejects gaps in priority coverage.
    #[test]
    fn test_validate_bands_gap() {
        let bands = vec![
            BandConfig {
                name: "a".to_string(),
                min_priority: 0,
                max_priority: 39,
                concurrency: 1,
                poll_interval_ms: 1000,
            },
            BandConfig {
                name: "b".to_string(),
                min_priority: 50,
                max_priority: 99,
                concurrency: 1,
                poll_interval_ms: 1000,
            },
        ];
        let result = validate_bands(&bands);
        assert!(result.is_err(), "Gaps should be rejected");
        let err = format!("{}", result.unwrap_err());
        assert!(err.contains("gap"), "Error should mention gap");
    }

    /// validate_bands rejects bands not starting at 0.
    #[test]
    fn test_validate_bands_no_zero_start() {
        let bands = vec![BandConfig {
            name: "a".to_string(),
            min_priority: 10,
            max_priority: 99,
            concurrency: 1,
            poll_interval_ms: 1000,
        }];
        assert!(
            validate_bands(&bands).is_err(),
            "Bands not starting at 0 should be rejected"
        );
    }

    /// validate_bands rejects bands not ending at 99.
    #[test]
    fn test_validate_bands_no_99_end() {
        let bands = vec![BandConfig {
            name: "a".to_string(),
            min_priority: 0,
            max_priority: 89,
            concurrency: 1,
            poll_interval_ms: 1000,
        }];
        assert!(
            validate_bands(&bands).is_err(),
            "Bands not ending at 99 should be rejected"
        );
    }

    /// validate_bands accepts the default 4-band configuration.
    #[test]
    fn test_validate_default_bands() {
        let bands = default_bands();
        assert!(
            validate_bands(&bands).is_ok(),
            "Default bands should be valid"
        );
    }

    /// Parser: `job Name on queue` sets the queue field correctly.
    #[test]
    fn test_parser_job_on_queue() {
        use crate::lexer::Lexer;
        use crate::parser::Parser;
        let src = "job SendEmail on emails (retry: 3) { perform(to) { print(to) } }";
        let tokens: Vec<_> = Lexer::new(src).collect();
        let mut parser = Parser::new(tokens);
        let prog = parser.parse().expect("Should parse without error");
        // Filter out Located wrappers to find the Job statement
        let job_stmt = prog.statements.iter().find(|s| {
            matches!(s, crate::ast::Statement::Job { .. })
                || matches!(s, crate::ast::Statement::Located { stmt, .. }
                    if matches!(stmt.as_ref(), crate::ast::Statement::Job { .. }))
        });
        assert!(job_stmt.is_some(), "Should have a Job statement");
        let inner = match job_stmt.unwrap() {
            crate::ast::Statement::Job { name, queue, .. } => (name.clone(), queue.clone()),
            crate::ast::Statement::Located { stmt, .. } => match stmt.as_ref() {
                crate::ast::Statement::Job { name, queue, .. } => (name.clone(), queue.clone()),
                _ => panic!("Expected Job"),
            },
            _ => panic!("Expected Job"),
        };
        assert_eq!(inner.0, "SendEmail");
        assert_eq!(inner.1, "emails");
    }

    /// Parser: `job Name (...)` without `on queue` defaults queue to "default".
    #[test]
    fn test_parser_job_default_queue() {
        use crate::lexer::Lexer;
        use crate::parser::Parser;
        let src = "job SendEmail (retry: 3) { perform(to) { print(to) } }";
        let tokens: Vec<_> = Lexer::new(src).collect();
        let mut parser = Parser::new(tokens);
        let prog = parser.parse().expect("Should parse without error");
        let job_stmt = prog.statements.iter().find(|s| {
            matches!(s, crate::ast::Statement::Job { .. })
                || matches!(s, crate::ast::Statement::Located { stmt, .. }
                    if matches!(stmt.as_ref(), crate::ast::Statement::Job { .. }))
        });
        assert!(job_stmt.is_some(), "Should have a Job statement");
        let inner = match job_stmt.unwrap() {
            crate::ast::Statement::Job { name, queue, .. } => (name.clone(), queue.clone()),
            crate::ast::Statement::Located { stmt, .. } => match stmt.as_ref() {
                crate::ast::Statement::Job { name, queue, .. } => (name.clone(), queue.clone()),
                _ => panic!("Expected Job"),
            },
            _ => panic!("Expected Job"),
        };
        assert_eq!(inner.0, "SendEmail");
        assert_eq!(inner.1, "default");
    }

    /// kv_set_nx returns true on first write, false on second write, preserving original value.
    #[test]
    fn test_kv_set_nx_basic() {
        with_clean_runtime(|| {
            let module = init();
            configure_in_memory(&module);
            let kv = JOB_RUNTIME.get_or_init_kv().unwrap();

            let first = kv::kv_set_nx(&kv, "test:nx:key", &Value::String("v1".to_string()), None)
                .expect("set_nx should not error");
            assert!(first, "First set_nx should return true");

            let second = kv::kv_set_nx(&kv, "test:nx:key", &Value::String("v2".to_string()), None)
                .expect("set_nx should not error");
            assert!(!second, "Second set_nx should return false");

            match kv::kv_get(&kv, "test:nx:key").unwrap() {
                Value::String(s) => assert_eq!(s, "v1", "Value should still be v1"),
                _ => panic!("Expected String"),
            }
        });
    }

    /// Atomic dedup: different payloads are not deduped.
    #[test]
    fn test_atomic_dedup_different_payloads() {
        with_clean_runtime(|| {
            JOB_RUNTIME
                .register_job(test_job_def_with_unique("DiffPldJob", "default", 3600))
                .unwrap();
            let module = init();
            configure_in_memory(&module);

            let mut p1 = HashMap::new();
            p1.insert("user".to_string(), Value::String("alice".to_string()));
            let mut p2 = HashMap::new();
            p2.insert("user".to_string(), Value::String("bob".to_string()));

            let id1 = enqueue_job(&module, "DiffPldJob", p1);
            let id2 = enqueue_job(&module, "DiffPldJob", p2);
            assert_ne!(id1, id2, "Different payloads should not be deduped");
        });
    }

    /// Retry pending key should preserve the original priority prefix.
    #[test]
    fn test_retry_pending_key_preserves_priority() {
        with_clean_runtime(|| {
            let mut opts = HashMap::new();
            opts.insert("priority".to_string(), JobOptionValue::Int(5)); // critical
            opts.insert("retry".to_string(), JobOptionValue::Int(2));
            let def = JobDefinition {
                name: "RetryPrioJob".to_string(),
                queue: "default".to_string(),
                perform_params: vec![],
                perform_contract: None,
                perform_body: Block { statements: vec![] },
                on_failure: None,
                options: opts,
            };
            JOB_RUNTIME.register_job(def).unwrap();
            let module = init();
            configure_in_memory(&module);

            let id = enqueue_job(&module, "RetryPrioJob", HashMap::new());
            let kv = JOB_RUNTIME.get_or_init_kv().unwrap();
            let data_key = format!("jobs:data:{}", id);

            match kv::kv_get(&kv, &data_key).unwrap() {
                Value::Map(data) => {
                    let pk = match data.get("pending_key") {
                        Some(Value::String(s)) => s.clone(),
                        _ => panic!("Expected pending_key string"),
                    };
                    assert!(
                        pk.starts_with("jobs:pending:05:"),
                        "Pending key should start with priority 05, got: {}",
                        pk
                    );
                }
                _ => panic!("Expected Map"),
            }
        });
    }

    /// worker_status() returns a Map with "bands" and "pending" keys.
    #[test]
    fn test_worker_status_returns_map() {
        with_clean_runtime(|| {
            let module = init();
            configure_in_memory(&module);

            let status_fn = get_fn(&module, "worker_status");
            let result = status_fn(&[]).unwrap();
            match result {
                Value::Map(m) => {
                    assert!(m.contains_key("bands"), "worker_status should have 'bands'");
                    assert!(
                        m.contains_key("pending"),
                        "worker_status should have 'pending'"
                    );
                    assert!(
                        m.contains_key("redis_transaction_conflicts"),
                        "worker_status should expose Redis conflict telemetry"
                    );
                }
                _ => panic!("worker_status should return a Map"),
            }
        });
    }

    /// worker_status() pending count reflects actual enqueued jobs.
    #[test]
    fn test_worker_status_pending_count() {
        with_clean_runtime(|| {
            JOB_RUNTIME
                .register_job(test_job_def("WsPendingJob", "default"))
                .unwrap();
            let module = init();
            configure_in_memory(&module);

            enqueue_job(&module, "WsPendingJob", HashMap::new());
            enqueue_job(&module, "WsPendingJob", HashMap::new());

            let status_fn = get_fn(&module, "worker_status");
            let result = status_fn(&[]).unwrap();
            match result {
                Value::Map(m) => match m.get("pending") {
                    Some(Value::Int(n)) => assert_eq!(*n, 2, "pending count should be 2"),
                    _ => panic!("Expected Int for pending"),
                },
                _ => panic!("Expected Map"),
            }
        });
    }

    /// scale_workers() errors when called before work_async() (no active bands).
    fn seed_scale_test_band() -> Arc<CancelToken> {
        let token = Arc::new(CancelToken::new());
        *JOB_RUNTIME.active_bands.lock().unwrap() = vec![BandConfig {
            name: "scale_test".into(),
            min_priority: 0,
            max_priority: 99,
            concurrency: 1,
            poll_interval_ms: 10,
        }];
        JOB_RUNTIME
            .band_worker_task_ids
            .lock()
            .unwrap()
            .insert("scale_test".into(), vec![777]);
        JOB_RUNTIME
            .band_cancel_arcs
            .lock()
            .unwrap()
            .insert("scale_test".into(), vec![token.clone()]);
        token
    }

    #[test]
    fn accepted_scale_cannot_target_a_later_publication() {
        with_temp_kv("scale_generation", |_| {
            seed_scale_test_band();
            let first = Arc::new(Membership::new());
            let old = Some(Arc::downgrade(&first));
            let next = Arc::new(Membership::new());
            *CURRENT_POOL.lock().unwrap() = Some(Arc::downgrade(&next));
            let result = scale_workers_with_spawn_and_liveness(
                "scale_test",
                2,
                |_, _, _, _| panic!("stale scale spawned a worker"),
                |_| true,
                Some(ScaleOrigin {
                    pool: &old,
                    cancel: &AtomicBool::new(false),
                }),
            );
            assert!(result.unwrap_err().to_string().contains("pool changed"));
            assert_eq!(
                JOB_RUNTIME.band_worker_task_ids.lock().unwrap()["scale_test"],
                vec![777]
            );
            *CURRENT_POOL.lock().unwrap() = None;
        });
    }

    #[test]
    fn stopped_endpoint_cannot_register_or_activate_late_workers() {
        for stopped_before_scale in [true, false] {
            with_temp_kv("stopped_endpoint", |_| {
                let original = seed_scale_test_band();
                let pool = Arc::new(Membership::new());
                let id = Some(Arc::downgrade(&pool));
                *CURRENT_POOL.lock().unwrap() = id.clone();
                // Stopping a socket does not change the running async pool ID.
                let stopped = AtomicBool::new(stopped_before_scale);
                let mut staged = None;
                let result = scale_workers_with_spawn_and_liveness(
                    "scale_test",
                    2,
                    |_, _, _, activation| {
                        staged = activation;
                        stopped.store(true, AtomicOrdering::Release);
                        Ok((Value::TaskHandle(888), Arc::new(CancelToken::new())))
                    },
                    |_| true,
                    Some(ScaleOrigin {
                        pool: &id,
                        cancel: &stopped,
                    }),
                );
                *CURRENT_POOL.lock().unwrap() = None;
                assert_eq!(
                    staged.is_none(),
                    stopped_before_scale,
                    "registered after stop"
                );
                if let Some(gate) = staged {
                    assert!(gate.recv().is_err(), "activated after stop");
                }
                assert!(result.is_err());
                assert_eq!(
                    JOB_RUNTIME.band_worker_task_ids.lock().unwrap()["scale_test"],
                    vec![777]
                );
                assert_eq!(JOB_RUNTIME.active_bands.lock().unwrap()[0].concurrency, 1);
                assert!(!original.is_cancelled());
            });
        }
    }

    #[test]
    fn scale_replaces_finished_workers_at_the_same_target() {
        with_temp_kv("scale_replace_finished", |_| {
            seed_scale_test_band();
            let mut calls = 0;
            scale_workers_with_spawn_and_liveness(
                "scale_test",
                1,
                |_, _, _, activation| {
                    calls += 1;
                    drop(activation);
                    Ok((Value::TaskHandle(888), Arc::new(CancelToken::new())))
                },
                |_| false,
                None,
            )
            .unwrap();
            assert_eq!(calls, 1);
            assert_eq!(
                JOB_RUNTIME.band_worker_task_ids.lock().unwrap()["scale_test"],
                vec![888]
            );
            assert_eq!(
                JOB_RUNTIME.band_cancel_arcs.lock().unwrap()["scale_test"].len(),
                1
            );
        });
    }

    #[test]
    fn scale_up_failure_preserves_old_pool_and_never_activates_partial_workers() {
        with_temp_kv("scale_failure", |_| {
            let original = seed_scale_test_band();
            let mut calls = 0;
            let mut worker = None;
            let result = scale_workers_with_spawn_and_liveness(
                "scale_test",
                3,
                |_, _, _, activation| {
                    calls += 1;
                    if calls == 2 {
                        return Err(IntentError::runtime_error(
                            "injected thread creation failure",
                        ));
                    }
                    worker = Some(std::thread::spawn(move || {
                        activation.is_none_or(|gate| gate.recv().is_ok())
                    }));
                    Ok((Value::TaskHandle(888), Arc::new(CancelToken::new())))
                },
                |_| true,
                None,
            );
            assert!(result.is_err());
            let entered_consuming_loop = worker.unwrap().join().unwrap();
            assert_eq!(
                JOB_RUNTIME.band_worker_task_ids.lock().unwrap()["scale_test"],
                vec![777]
            );
            let tokens = JOB_RUNTIME.band_cancel_arcs.lock().unwrap();
            assert_eq!(tokens["scale_test"].len(), 1);
            assert!(Arc::ptr_eq(&tokens["scale_test"][0], &original));
            assert!(!original.is_cancelled());
            assert_eq!(JOB_RUNTIME.active_bands.lock().unwrap()[0].concurrency, 1);
            assert!(
                !entered_consuming_loop,
                "an unpublished worker could process jobs after failed scaling"
            );
        });
    }

    #[test]
    fn scale_up_activates_only_after_publication_and_scale_down_is_preserved() {
        with_temp_kv("scale_success", |_| {
            let original = seed_scale_test_band();
            let added = Arc::new(CancelToken::new());
            let mut worker = None;
            scale_workers_with_spawn_and_liveness(
                "scale_test",
                2,
                |_, _, _, activation| {
                    let gate = activation.expect("new workers must be staged");
                    worker = Some(std::thread::spawn(move || {
                        gate.recv().unwrap();
                        assert_eq!(
                            JOB_RUNTIME.band_worker_task_ids.lock().unwrap()["scale_test"],
                            vec![777, 888]
                        );
                        assert_eq!(JOB_RUNTIME.active_bands.lock().unwrap()[0].concurrency, 2);
                    }));
                    Ok((Value::TaskHandle(888), added.clone()))
                },
                |_| true,
                None,
            )
            .unwrap();
            worker.unwrap().join().unwrap();
            scale_workers_with_spawn_and_liveness(
                "scale_test",
                1,
                |_, _, _, _| panic!("scale-down must not spawn"),
                |_| true,
                None,
            )
            .unwrap();
            assert!(added.is_cancelled());
            assert!(!original.is_cancelled());
            assert_eq!(
                JOB_RUNTIME.band_worker_task_ids.lock().unwrap()["scale_test"],
                vec![777]
            );
            assert_eq!(JOB_RUNTIME.active_bands.lock().unwrap()[0].concurrency, 1);
        });
    }

    #[test]
    fn test_scale_workers_no_active_bands() {
        with_clean_runtime(|| {
            let module = init();
            configure_in_memory(&module);

            let scale_fn = get_fn(&module, "scale_workers");
            let result = scale_fn(&[Value::String("normal".to_string()), Value::Int(2)]);
            assert!(
                result.is_err(),
                "scale_workers without active bands should error"
            );
        });
    }

    /// scale_workers() errors for count < 1.
    #[test]
    fn test_scale_workers_count_below_one() {
        with_clean_runtime(|| {
            let module = init();
            configure_in_memory(&module);

            let scale_fn = get_fn(&module, "scale_workers");
            let result = scale_fn(&[Value::String("normal".to_string()), Value::Int(0)]);
            assert!(result.is_err(), "scale_workers with count 0 should error");
        });
    }

    /// parse_bands_and_queues parses custom band configs from "bands" key.
    #[test]
    fn test_parse_bands_and_queues_custom_bands() {
        let mut band_map = HashMap::new();
        band_map.insert("name".to_string(), Value::String("fast".to_string()));
        band_map.insert("min_priority".to_string(), Value::Int(0));
        band_map.insert("max_priority".to_string(), Value::Int(99));
        band_map.insert("concurrency".to_string(), Value::Int(2));

        let mut opts = HashMap::new();
        opts.insert(
            "bands".to_string(),
            Value::array(vec![Value::Map(band_map)]),
        );

        let result = parse_bands_and_queues(&[Value::Map(opts)]);
        assert!(result.is_ok(), "Custom bands should parse OK");
        let (bands, queues) = result.unwrap();
        assert_eq!(bands.len(), 1);
        assert_eq!(bands[0].name, "fast");
        assert_eq!(bands[0].concurrency, 2);
        assert!(queues.is_none());
    }

    /// parse_bands_and_queues without "bands" key falls back to single legacy band.
    #[test]
    fn test_parse_bands_and_queues_legacy_fallback() {
        let mut opts = HashMap::new();
        opts.insert("poll_interval".to_string(), Value::Int(500));
        opts.insert("concurrency".to_string(), Value::Int(3));

        let (bands, _) = parse_bands_and_queues(&[Value::Map(opts)]).unwrap();
        assert_eq!(bands.len(), 1, "Legacy fallback should produce one band");
        assert_eq!(bands[0].name, "normal");
        assert_eq!(bands[0].poll_interval_ms, 500);
        assert_eq!(bands[0].concurrency, 3);
    }

    /// BandStats atomic counters track active, completed, and failed counts correctly.
    #[test]
    fn test_band_stats_increment() {
        let stats = Arc::new(BandStats::new());
        stats
            .active
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        stats
            .completed
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        stats
            .failed
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        stats
            .total_duration_ms
            .fetch_add(42, std::sync::atomic::Ordering::Relaxed);

        assert_eq!(stats.active.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(
            stats.completed.load(std::sync::atomic::Ordering::Relaxed),
            1
        );
        assert_eq!(stats.failed.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(
            stats
                .total_duration_ms
                .load(std::sync::atomic::Ordering::Relaxed),
            42
        );
    }

    /// get_or_create_band_stats returns the same Arc for the same band name.
    #[test]
    fn test_get_or_create_band_stats_idempotent() {
        with_clean_runtime(|| {
            let stats1 = JOB_RUNTIME.get_or_create_band_stats("critical");
            let stats2 = JOB_RUNTIME.get_or_create_band_stats("critical");
            stats1
                .completed
                .fetch_add(5, std::sync::atomic::Ordering::Relaxed);
            assert_eq!(
                stats2.completed.load(std::sync::atomic::Ordering::Relaxed),
                5,
                "Should return the same Arc for the same band name"
            );
        });
    }

    /// default_bands() returns exactly 4 bands covering 0-99 with 10 total workers.
    #[test]
    fn test_default_bands_count_and_coverage() {
        let bands = default_bands();
        assert_eq!(bands.len(), 4, "default_bands() should return 4 bands");
        let total_workers: usize = bands.iter().map(|b| b.concurrency).sum();
        assert_eq!(total_workers, 10, "default bands should total 10 workers");
        assert_eq!(bands[0].min_priority, 0, "first band must start at 0");
        assert_eq!(
            bands[bands.len() - 1].max_priority,
            99,
            "last band must end at 99"
        );
        // Contiguous coverage
        for i in 1..bands.len() {
            assert_eq!(
                bands[i].min_priority,
                bands[i - 1].max_priority + 1,
                "bands must be contiguous at index {}",
                i
            );
        }
    }

    /// A band worker with range 0-9 should NOT claim a job enqueued at priority 50.
    #[test]
    fn test_band_isolation_worker_ignores_outside_range() {
        with_clean_runtime(|| {
            // Register a job with priority 50 (normal band)
            let mut opts = HashMap::new();
            opts.insert("priority".to_string(), JobOptionValue::Int(50));
            let def = JobDefinition {
                name: "TaggedJob".to_string(),
                queue: "default".to_string(),
                perform_params: vec![],
                perform_contract: None,
                perform_body: crate::ast::Block { statements: vec![] },
                on_failure: None,
                options: opts,
            };
            JOB_RUNTIME.register_job(def).unwrap();

            let module = init();
            configure_in_memory(&module);

            // Enqueue the job (priority comes from job definition)
            let enqueue_fn = get_fn(&module, "enqueue");
            let mut payload = HashMap::new();
            payload.insert(
                "tag".to_string(),
                Value::String("normal-priority".to_string()),
            );
            let result =
                enqueue_fn(&[Value::String("TaggedJob".to_string()), Value::Map(payload)]).unwrap();
            let job_id = match result {
                Value::EnumValue { values, .. } => match &values[0] {
                    Value::String(s) => s.clone(),
                    _ => panic!("Expected string ID"),
                },
                _ => panic!("Expected Ok"),
            };

            // An eligible critical control shows the worker claims in its band.
            let mut opts = HashMap::new();
            opts.insert("priority".to_string(), JobOptionValue::Int(5));
            JOB_RUNTIME
                .register_job(test_job_def_with_opts("CriticalJob", "default", opts))
                .unwrap();
            let control = enqueue_job(&module, "CriticalJob", HashMap::new());

            // Run a critical-band worker (range 0-9) through a pass that finds
            // nothing more to run after the control.
            let worker = IdleWorker::start(BandConfig {
                name: "critical".to_string(),
                min_priority: 0,
                max_priority: 9,
                concurrency: 1,
                poll_interval_ms: 50,
            });
            worker.wait_idle_after(&module, &control);
            assert_status(&job_record(&module, &control), "completed");
            // Job at priority 50 should still be pending — critical worker should not have claimed it
            assert_still_queued(&module, &job_id, "pending");
            worker.stop();
            assert_still_queued(&module, &job_id, "pending");
        });
    }

    /// parse_band_config accepts the design-doc format: "range" array + "poll" key.
    #[test]
    fn test_parse_band_config_range_poll_format() {
        let mut m = HashMap::new();
        m.insert("name".to_string(), Value::String("payments".to_string()));
        m.insert(
            "range".to_string(),
            Value::array(vec![Value::Int(0), Value::Int(15)]),
        );
        m.insert("poll".to_string(), Value::Int(500));
        m.insert("concurrency".to_string(), Value::Int(3));

        let result = parse_band_config(&m);
        assert!(
            result.is_ok(),
            "range+poll format should parse OK: {:?}",
            result
        );
        let band = result.unwrap();
        assert_eq!(band.name, "payments");
        assert_eq!(band.min_priority, 0);
        assert_eq!(band.max_priority, 15);
        assert_eq!(band.poll_interval_ms, 500);
        assert_eq!(band.concurrency, 3);
    }

    /// parse_band_config rejects poll interval below 100ms (e.g., 50ms).
    #[test]
    fn test_parse_band_config_poll_below_100ms() {
        let mut m = HashMap::new();
        m.insert("name".to_string(), Value::String("fast".to_string()));
        m.insert("min_priority".to_string(), Value::Int(0));
        m.insert("max_priority".to_string(), Value::Int(99));
        m.insert("concurrency".to_string(), Value::Int(1));
        m.insert("poll".to_string(), Value::Int(50));
        let result = parse_band_config(&m);
        assert!(result.is_err(), "poll 50ms should be rejected (min 100ms)");
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("100ms"),
            "Error should mention 100ms minimum, got: {}",
            msg
        );
    }

    fn status_pauses() -> Vec<String> {
        let Value::Map(status) = worker_status_impl().unwrap() else {
            panic!()
        };
        let Some(Value::Array(queues)) = status.get("paused_queues") else {
            panic!()
        };
        queues
            .iter()
            .map(|queue| match queue {
                Value::String(name) => name.clone(),
                _ => panic!("expected a queue name"),
            })
            .collect()
    }

    #[test]
    fn test_pause_resume_queue_basic() {
        with_temp_kv("ntnt_pause_test.db", |_| {
            assert!(status_pauses().is_empty());
            pause_queue_impl("emails").unwrap();
            assert_eq!(status_pauses(), vec!["emails".to_string()]);
            resume_queue_impl("emails").unwrap();
            assert!(status_pauses().is_empty());
        });
    }

    #[test]
    fn test_pause_queue_persisted_in_kv() {
        with_temp_kv("ntnt_pause_kv_test.db", |kv| {
            pause_queue_impl("webhooks").unwrap();

            let val = kv::kv_get(kv, "jobs:paused:webhooks").unwrap();
            assert!(
                matches!(val, Value::String(ref s) if !s.is_empty()),
                "jobs:paused:webhooks should be set in KV, got {:?}",
                val
            );

            resume_queue_impl("webhooks").unwrap();

            let val = kv::kv_get(kv, "jobs:paused:webhooks").unwrap();
            assert!(
                matches!(val, Value::Unit),
                "jobs:paused:webhooks should be deleted after resume, got {:?}",
                val
            );
        });
    }

    #[test]
    fn status_refreshes_an_external_pause() {
        with_temp_kv("ntnt_pause_refresh_test.db", |kv| {
            kv::kv_set(
                kv,
                "jobs:paused:billing",
                &Value::String("123456789".to_string()),
                None,
            )
            .unwrap();

            assert_eq!(status_pauses(), vec!["billing".to_string()]);
        });
    }

    // ── Rate Limit Tests ─────────────────────────────────────────────────────

    #[test]
    fn test_parse_rate_limit_valid() {
        for (input, count, window) in [
            ("10/second", 10u64, 1u64),
            ("100/minute", 100, 60),
            ("1000/hour", 1000, 3600),
        ] {
            let rl =
                parse_rate_limit(input).unwrap_or_else(|| panic!("expected Some for '{}'", input));
            assert_eq!(rl.count, count, "count for '{}'", input);
            assert_eq!(rl.window_secs, window, "window_secs for '{}'", input);
        }
    }

    #[test]
    fn test_parse_rate_limit_invalid() {
        for (input, reason) in [
            ("0/second", "zero count is invalid"),
            ("10/day", "day not supported"),
            ("abc/second", "non-numeric count"),
            ("10", "missing interval"),
            ("", "empty string"),
        ] {
            assert!(parse_rate_limit(input).is_none(), "{}", reason);
        }
    }

    #[test]
    fn test_rate_limit_kv_counter_increments() {
        with_temp_kv("ntnt_rate_limit_counter_test.db", |kv| {
            let rl_key = "jobs:ratelimit:SendEmail:1000000";
            let c1 = kv::kv_incr(kv, rl_key, 1).unwrap();
            let c2 = kv::kv_incr(kv, rl_key, 1).unwrap();
            let c3 = kv::kv_incr(kv, rl_key, 1).unwrap();
            assert_eq!(c1, 1);
            assert_eq!(c2, 2);
            assert_eq!(c3, 3);
        });
    }

    #[test]
    fn test_rate_limit_window_key_format() {
        // Verify window_start calculation is stable within a window.
        let window_secs = 60u64;
        let now_secs = 1_700_000_100i64; // arbitrary timestamp
        let window_start = now_secs - (now_secs % window_secs as i64);
        let key = format!("jobs:ratelimit:SendEmail:{}", window_start);
        assert!(key.starts_with("jobs:ratelimit:SendEmail:"));
        // window_start should be a multiple of 60
        assert_eq!(window_start % 60, 0);
    }

    // ── Concurrency Limit Tests ───────────────────────────────────────────────

    /// A running job keeps its slot for as long as its lease is live, however
    /// long that is, and frees it when its attempt ends. The rival's refused
    /// attempts run on the store's test clock; the owner never finishes on
    /// its own.
    #[test]
    fn test_live_slot_owner_keeps_capacity_until_its_attempt_ends() {
        with_clean_runtime(|| {
            let dir = tempfile::tempdir().unwrap();
            let marks = dir.path().join("marks.txt");
            let source_file = dir.path().join("slots.tnt");
            let source = format!(
                r#"
import {{ append_file }} from "std/fs"
import {{ channel, recv }} from "std/concurrent"
job Limited on default (retry: 0, concurrency: 1) {{
    perform(name: String, hold: Bool) {{
        unwrap(append_file({marks}, name + "\n"))
        if hold {{
            let [open, held] = channel()
            recv(held)
        }}
    }}
}}
"#,
                marks = serde_json::to_string(marks.to_str().unwrap()).unwrap()
            );
            std::fs::write(&source_file, &source).unwrap();
            let ast = crate::parser::Parser::new(crate::lexer::Lexer::new(&source).collect())
                .parse()
                .unwrap();
            crate::interpreter::Interpreter::new().eval(&ast).unwrap();
            JOB_RUNTIME.set_source_file(source_file.to_str().unwrap().into());
            *JOB_RUNTIME.kv_url.lock().unwrap() =
                dir.path().join("jobs.db").to_str().unwrap().into();
            *JOB_RUNTIME.lease_policy.write().unwrap() = leases::Policy {
                duration_ms: 3_600_000,
            };
            let handle = JOB_RUNTIME.get_or_init_kv().unwrap();
            // Ahead of every enqueue time, so both jobs are due on this clock.
            let start = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64
                + 60;
            kv::set_sqlite_test_time(&handle, start);
            let module = init();
            let enqueue = |name: &str, hold: bool| match get_fn(&module, "enqueue")(&[
                Value::String("Limited".into()),
                Value::Map(HashMap::from([
                    ("name".to_string(), Value::String(name.into())),
                    ("hold".to_string(), Value::Bool(hold)),
                ])),
            ])
            .unwrap()
            {
                Value::EnumValue { values, .. } => match &values[0] {
                    Value::String(id) => id.clone(),
                    other => panic!("expected a job ID, got {other:?}"),
                },
                other => panic!("expected Ok, got {other:?}"),
            };
            let band = |name: &str| BandConfig {
                name: name.into(),
                min_priority: 0,
                max_priority: 99,
                concurrency: 1,
                poll_interval_ms: 50,
            };
            enqueue("A", true);
            let owner = IdleWorker::start(band("owner"));
            owner.drive_until("recorded A", || {
                std::fs::read_to_string(&marks).is_ok_and(|text| text == "A\n")
            });
            let b = enqueue("B", false);
            let rival = IdleWorker::start(band("rival"));
            let refused = rival.wait_idle_rewritten(&module, &b, &job_record(&module, &b));
            assert_still_queued(&module, &b, "pending");

            // Older releases kept slots in a counter whose TTL lapsed 310
            // seconds after its last refresh, even with the owner still running.
            kv::set_sqlite_test_time(&handle, start + 311);
            rival.resume();
            rival.wait_idle_rewritten(&module, &b, &refused);
            assert_still_queued(&module, &b, "pending");
            assert_eq!(std::fs::read_to_string(&marks).unwrap(), "A\n");

            // Stopping the owner ends its attempt and frees the slot at once.
            owner.stop();
            rival.resume();
            rival.wait_idle_after(&module, &b);
            assert_status(&job_record(&module, &b), "completed");
            assert_eq!(std::fs::read_to_string(&marks).unwrap(), "A\nB\n");
            rival.stop();
            JOB_RUNTIME.reset();
        });
    }

    // ── Batch Tests ───────────────────────────────────────────────────────────

    #[test]
    fn test_batch_create() {
        with_clean_runtime(|| {
            let module = init();
            let batch_fn = get_fn(&module, "batch");
            let result = batch_fn(&[Value::String("csv-import".to_string())]).unwrap();
            match result {
                Value::Map(ref m) => {
                    assert!(
                        matches!(m.get("_batch_id"), Some(Value::String(_))),
                        "batch handle must have _batch_id string field"
                    );
                }
                _ => panic!("batch() must return a Map"),
            }
        });
    }

    #[test]
    fn test_batch_enqueue_buffers() {
        with_temp_kv("ntnt_batch_buffer_test.db", |kv| {
            JOB_RUNTIME
                .register_job(test_job_def("ProcessRow", "imports"))
                .unwrap();
            let module = init();
            let batch_fn = get_fn(&module, "batch");
            let enqueue_fn = get_fn(&module, "enqueue");

            let handle = batch_fn(&[Value::String("test-batch".to_string())]).unwrap();

            // Enqueue into batch — should NOT write to KV
            let mut payload = HashMap::new();
            payload.insert("row_id".to_string(), Value::String("r1".to_string()));
            let result = enqueue_fn(&[
                handle.clone(),
                Value::String("ProcessRow".to_string()),
                Value::Map(payload),
            ])
            .unwrap();
            assert!(
                matches!(result, Value::EnumValue { ref variant, .. } if variant == "Ok"),
                "enqueue to batch must return Ok"
            );

            // No pending keys in KV
            let pending_keys = kv::kv_list(kv, Some("jobs:pending:")).unwrap_or_default();
            assert!(
                pending_keys.is_empty(),
                "No jobs:pending: keys should exist before seal"
            );
            // No job data in KV
            let data_keys = kv::kv_list(kv, Some("jobs:data:")).unwrap_or_default();
            assert!(
                data_keys.is_empty(),
                "No jobs:data: keys should exist before seal"
            );
        });
    }

    #[test]
    fn test_batch_seal_writes_jobs() {
        with_temp_kv("ntnt_batch_seal_test.db", |kv| {
            JOB_RUNTIME
                .register_job(test_job_def("ProcessRow", "imports"))
                .unwrap();
            let module = init();
            let batch_fn = get_fn(&module, "batch");
            let enqueue_fn = get_fn(&module, "enqueue");
            let seal_fn = get_fn(&module, "seal");

            let handle = batch_fn(&[Value::String("seal-test".to_string())]).unwrap();

            for i in 0..3 {
                let mut payload = HashMap::new();
                payload.insert("row_id".to_string(), Value::String(format!("r{}", i)));
                enqueue_fn(&[
                    handle.clone(),
                    Value::String("ProcessRow".to_string()),
                    Value::Map(payload),
                ])
                .unwrap();
            }

            let seal_result = seal_fn(std::slice::from_ref(&handle)).unwrap();
            assert!(
                matches!(seal_result, Value::EnumValue { ref variant, .. } if variant == "Ok"),
                "seal() must return Ok"
            );

            // Batch metadata written to KV
            let bid = match &handle {
                Value::Map(m) => match m.get("_batch_id") {
                    Some(Value::String(s)) => s.clone(),
                    _ => panic!("no _batch_id"),
                },
                _ => panic!("not a map"),
            };
            let meta = kv::kv_get(kv, &format!("jobs:batch:{}", bid)).unwrap();
            assert!(
                matches!(meta, Value::Map(_)),
                "batch metadata must be in KV"
            );
            match meta {
                Value::Map(ref m) => {
                    assert!(
                        matches!(m.get("status"), Some(Value::String(s)) if s == "sealed"),
                        "status must be sealed"
                    );
                    assert!(
                        matches!(m.get("total"), Some(Value::Int(3))),
                        "total must be 3"
                    );
                    assert!(
                        matches!(m.get("pending"), Some(Value::Int(3))),
                        "pending must be 3"
                    );
                }
                _ => unreachable!(),
            }

            // 3 jobs written to KV
            let data_keys = kv::kv_list(kv, Some("jobs:data:")).unwrap_or_default();
            assert_eq!(
                data_keys.len(),
                3,
                "3 jobs:data: entries expected after seal"
            );
            let pending_keys = kv::kv_list(kv, Some("jobs:pending:")).unwrap_or_default();
            assert_eq!(
                pending_keys.len(),
                3,
                "3 jobs:pending: entries expected after seal"
            );
        });
    }

    #[test]
    fn test_batch_seal_empty() {
        with_temp_kv("ntnt_batch_empty_test.db", |kv| {
            let module = init();
            let batch_fn = get_fn(&module, "batch");
            let seal_fn = get_fn(&module, "seal");

            let handle = batch_fn(&[Value::String("empty-batch".to_string())]).unwrap();
            let seal_result = seal_fn(std::slice::from_ref(&handle)).unwrap();
            assert!(
                matches!(seal_result, Value::EnumValue { ref variant, .. } if variant == "Ok"),
                "seal() on empty batch must return Ok"
            );

            let bid = match &handle {
                Value::Map(m) => match m.get("_batch_id") {
                    Some(Value::String(s)) => s.clone(),
                    _ => panic!("no _batch_id"),
                },
                _ => panic!("not a map"),
            };
            let meta = kv::kv_get(kv, &format!("jobs:batch:{}", bid)).unwrap();
            match meta {
                Value::Map(ref m) => {
                    assert!(
                        matches!(m.get("status"), Some(Value::String(s)) if s == "complete"),
                        "status must be complete"
                    );
                    assert!(
                        matches!(m.get("total"), Some(Value::Int(0))),
                        "total must be 0"
                    );
                    assert!(
                        matches!(m.get("fired_success"), Some(Value::Bool(true))),
                        "fired_success must be true"
                    );
                    assert!(
                        matches!(m.get("fired_complete"), Some(Value::Bool(true))),
                        "fired_complete must be true"
                    );
                }
                _ => panic!("expected batch metadata map"),
            }
        });
    }

    #[test]
    fn test_batch_status() {
        with_temp_kv("ntnt_batch_status_test.db", |_kv| {
            JOB_RUNTIME
                .register_job(test_job_def("ProcessRow", "imports"))
                .unwrap();
            let module = init();
            let batch_fn = get_fn(&module, "batch");
            let enqueue_fn = get_fn(&module, "enqueue");
            let seal_fn = get_fn(&module, "seal");
            let status_fn = get_fn(&module, "batch_status");

            let handle = batch_fn(&[Value::String("status-test".to_string())]).unwrap();
            let mut payload = HashMap::new();
            payload.insert("x".to_string(), Value::Int(1));
            enqueue_fn(&[
                handle.clone(),
                Value::String("ProcessRow".to_string()),
                Value::Map(payload),
            ])
            .unwrap();
            seal_fn(std::slice::from_ref(&handle)).unwrap();

            // Query via handle
            let result = status_fn(std::slice::from_ref(&handle)).unwrap();
            let meta = match result {
                Value::EnumValue {
                    ref variant,
                    ref values,
                    ..
                } if variant == "Ok" => &values[0],
                _ => panic!("batch_status must return Ok"),
            };
            match meta {
                Value::Map(m) => {
                    assert!(
                        matches!(m.get("total"), Some(Value::Int(1))),
                        "total must be 1"
                    );
                    assert!(
                        matches!(m.get("pending"), Some(Value::Int(1))),
                        "pending must be 1"
                    );
                    assert!(
                        matches!(m.get("status"), Some(Value::String(s)) if s == "sealed"),
                        "status must be sealed"
                    );
                }
                _ => panic!("expected map in Ok"),
            }

            // Also query by string ID
            let bid = match &handle {
                Value::Map(m) => match m.get("_batch_id") {
                    Some(Value::String(s)) => s.clone(),
                    _ => panic!("no _batch_id"),
                },
                _ => panic!("not a map"),
            };
            let result2 = status_fn(&[Value::String(bid)]).unwrap();
            assert!(
                matches!(result2, Value::EnumValue { ref variant, .. } if variant == "Ok"),
                "batch_status by string ID must return Ok"
            );
        });
    }

    #[test]
    fn test_batch_seal_idempotent() {
        with_temp_kv("ntnt_batch_idempotent_test.db", |_kv| {
            let module = init();
            let batch_fn = get_fn(&module, "batch");
            let seal_fn = get_fn(&module, "seal");

            let handle = batch_fn(&[Value::String("idempotent-batch".to_string())]).unwrap();
            // First seal
            seal_fn(std::slice::from_ref(&handle)).unwrap();
            // Second seal — must be no-op (Ok, not an error)
            let result = seal_fn(std::slice::from_ref(&handle)).unwrap();
            assert!(
                matches!(result, Value::EnumValue { ref variant, .. } if variant == "Ok"),
                "second seal must return Ok (no-op)"
            );
        });
    }

    #[test]
    fn test_enqueue_after_seal_rejected() {
        with_temp_kv("ntnt_batch_enqueue_after_seal_test.db", |_kv| {
            JOB_RUNTIME
                .register_job(test_job_def("ProcessRow", "imports"))
                .unwrap();
            let module = init();
            let batch_fn = get_fn(&module, "batch");
            let enqueue_fn = get_fn(&module, "enqueue");
            let seal_fn = get_fn(&module, "seal");

            let handle = batch_fn(&[Value::String("sealed-batch".to_string())]).unwrap();
            seal_fn(std::slice::from_ref(&handle)).unwrap();

            // Try to enqueue after seal — must return an error
            let mut payload = HashMap::new();
            payload.insert("x".to_string(), Value::Int(1));
            let result = enqueue_fn(&[
                handle.clone(),
                Value::String("ProcessRow".to_string()),
                Value::Map(payload),
            ]);
            assert!(result.is_err(), "enqueue after seal must return an error");
        });
    }

    #[test]
    fn test_batch_id_propagation_into_job_kv_data() {
        with_temp_kv("ntnt_batch_id_prop_test.db", |kv| {
            JOB_RUNTIME
                .register_job(test_job_def("ProcessRow", "imports"))
                .unwrap();
            let module = init();
            let batch_fn = get_fn(&module, "batch");
            let enqueue_fn = get_fn(&module, "enqueue");
            let seal_fn = get_fn(&module, "seal");

            let handle = batch_fn(&[Value::String("id-prop-test".to_string())]).unwrap();
            let bid = match &handle {
                Value::Map(m) => match m.get("_batch_id") {
                    Some(Value::String(s)) => s.clone(),
                    _ => panic!("no _batch_id"),
                },
                _ => panic!("not a map"),
            };

            let mut payload = HashMap::new();
            payload.insert("row_id".to_string(), Value::String("r1".to_string()));
            enqueue_fn(&[
                handle.clone(),
                Value::String("ProcessRow".to_string()),
                Value::Map(payload),
            ])
            .unwrap();
            seal_fn(std::slice::from_ref(&handle)).unwrap();

            // Verify each job's data map contains batch_id
            let data_keys = kv::kv_list(kv, Some("jobs:data:")).unwrap_or_default();
            assert_eq!(data_keys.len(), 1, "expected 1 job data entry");
            for key in &data_keys {
                let job_data = kv::kv_get(kv, key).unwrap();
                match job_data {
                    Value::Map(ref m) => {
                        assert!(
                            matches!(m.get("batch_id"), Some(Value::String(ref s)) if s == &bid),
                            "job data must contain batch_id matching the batch: got {:?}",
                            m.get("batch_id")
                        );
                    }
                    _ => panic!("job data must be a Map"),
                }
            }
        });
    }

    // ── Phase 2: Batch counter update tests ──────────────────────────────────

    /// Helper: build a minimal job_data map with a batch_id field.
    fn batch_job_data(job_id: &str, batch_id: &str) -> HashMap<String, Value> {
        let mut m = HashMap::new();
        m.insert("id".to_string(), Value::String(job_id.to_string()));
        m.insert("batch_id".to_string(), Value::String(batch_id.to_string()));
        m.insert("type".to_string(), Value::String("ProcessRow".to_string()));
        m
    }

    /// Helper: read batch metadata from KV, panicking if absent or non-map.
    fn read_batch_meta(kv: &Value, batch_id: &str) -> HashMap<String, Value> {
        let key = format!("jobs:batch:{}", batch_id);
        let mut m = match kv::kv_get(kv, &key).unwrap() {
            Value::Map(m) => m,
            other => panic!("expected batch metadata map, got {:?}", other),
        };
        // Merge authoritative atomic counter values (mirrors batch_status()).
        let cp = format!("jobs:batch:{}:counter", batch_id);
        for counter in &["pending", "succeeded", "dead", "cancelled"] {
            if let Ok(Value::Int(n)) = kv::kv_get(kv, &format!("{}:{}", cp, counter)) {
                m.insert(counter.to_string(), Value::Int(n));
            }
        }
        m
    }

    /// Get the KV handle from JOB_RUNTIME — the SAME handle that seal(), enqueue(),
    /// and enqueue_into() use internally. Tests should use this instead of the `kv`
    /// closure param from with_temp_kv() to avoid handle mismatch issues where the
    /// closure's handle and the runtime's cached handle point to different store_ids.
    fn runtime_kv() -> Value {
        JOB_RUNTIME.get_or_init_kv().unwrap()
    }

    /// Find all non-callback job IDs belonging to a specific batch.
    fn batch_job_ids(_kv: &Value, batch_id: &str) -> Vec<String> {
        let kv = runtime_kv();
        let data_keys = kv::kv_list(&kv, Some("jobs:data:")).unwrap_or_default();
        let mut result = Vec::new();
        for key in &data_keys {
            let jid = match key.strip_prefix("jobs:data:") {
                Some(s) => s.to_string(),
                None => continue,
            };
            if jid.starts_with("cb-") {
                continue;
            }
            if let Ok(Value::Map(m)) = kv::kv_get(&kv, key) {
                if let Some(Value::String(bid)) = m.get("batch_id") {
                    if bid == batch_id {
                        result.push(jid);
                    }
                }
            }
        }
        result
    }

    /// Initialize the atomic counter keys that seal() normally creates.
    /// Tests that bypass seal() must call this.
    fn init_batch_counters(kv: &Value, batch_id: &str, pending: i64) {
        let cp = format!("jobs:batch:{}:counter", batch_id);
        kv::kv_set(kv, &format!("{}:pending", cp), &Value::Int(pending), None).unwrap();
        kv::kv_set(kv, &format!("{}:succeeded", cp), &Value::Int(0), None).unwrap();
        kv::kv_set(kv, &format!("{}:dead", cp), &Value::Int(0), None).unwrap();
        kv::kv_set(kv, &format!("{}:cancelled", cp), &Value::Int(0), None).unwrap();
    }

    #[test]
    fn test_batch_counter_update_on_completed_job() {
        // A job completing in a batch decrements pending and increments succeeded.
        with_temp_kv("ntnt_phase2_completed.db", |kv| {
            let batch_id = "test-batch-completed";
            let job_id = "job-001";

            // Write initial batch metadata: 1 job pending.
            let meta = build_batch_meta(batch_id, "test", "0", "sealed", 1, 1);
            kv::kv_set(
                kv,
                &format!("jobs:batch:{}", batch_id),
                &Value::Map(meta),
                None,
            )
            .unwrap();
            init_batch_counters(kv, batch_id, 1);

            let job_data = batch_job_data(job_id, batch_id);
            update_batch_on_terminal(kv, &job_data, job_id, "succeeded").unwrap();

            let updated = read_batch_meta(kv, batch_id);
            assert!(
                matches!(updated.get("pending"), Some(Value::Int(0))),
                "pending should be 0 after sole job completes"
            );
            assert!(
                matches!(updated.get("succeeded"), Some(Value::Int(1))),
                "succeeded should be 1"
            );
            assert!(
                matches!(updated.get("dead"), Some(Value::Int(0))),
                "dead should remain 0"
            );
        });
    }

    #[test]
    fn test_batch_status_complete_when_all_jobs_finish() {
        // When all jobs complete, batch status becomes "complete" and fired_complete is set.
        with_temp_kv("ntnt_phase2_complete_status.db", |kv| {
            let batch_id = "test-batch-all-done";

            // 2 jobs pending.
            let meta = build_batch_meta(batch_id, "all-done", "0", "sealed", 2, 2);
            kv::kv_set(
                kv,
                &format!("jobs:batch:{}", batch_id),
                &Value::Map(meta),
                None,
            )
            .unwrap();
            init_batch_counters(kv, batch_id, 2);

            // First job completes — pending should go to 1, not yet complete.
            update_batch_on_terminal(kv, &batch_job_data("job-a", batch_id), "job-a", "succeeded")
                .unwrap();
            let mid = read_batch_meta(kv, batch_id);
            assert!(
                matches!(mid.get("pending"), Some(Value::Int(1))),
                "pending should be 1 after first of two jobs"
            );
            assert!(
                !matches!(mid.get("fired_complete"), Some(Value::Bool(true))),
                "fired_complete must not be set yet"
            );

            // Second job completes — batch should now be complete.
            update_batch_on_terminal(kv, &batch_job_data("job-b", batch_id), "job-b", "succeeded")
                .unwrap();
            let final_meta = read_batch_meta(kv, batch_id);
            assert!(
                matches!(final_meta.get("pending"), Some(Value::Int(0))),
                "pending should be 0"
            );
            assert!(
                matches!(final_meta.get("fired_complete"), Some(Value::Bool(true))),
                "fired_complete must be true"
            );
            assert!(
                matches!(
                    final_meta.get("status"),
                    Some(Value::String(s)) if s == "complete"
                ),
                "status must be 'complete'"
            );
            assert!(
                final_meta.contains_key("completed_at"),
                "completed_at must be set"
            );
        });
    }

    #[test]
    fn test_batch_fired_success_when_all_succeed() {
        // fired_success is set only when pending reaches 0 with no deaths or cancellations.
        with_temp_kv("ntnt_phase2_fired_success.db", |kv| {
            let batch_id = "test-batch-success";

            let meta = build_batch_meta(batch_id, "success-batch", "0", "sealed", 1, 1);
            kv::kv_set(
                kv,
                &format!("jobs:batch:{}", batch_id),
                &Value::Map(meta),
                None,
            )
            .unwrap();
            init_batch_counters(kv, batch_id, 1);

            update_batch_on_terminal(
                kv,
                &batch_job_data("job-ok", batch_id),
                "job-ok",
                "succeeded",
            )
            .unwrap();

            let final_meta = read_batch_meta(kv, batch_id);
            assert!(
                matches!(final_meta.get("fired_success"), Some(Value::Bool(true))),
                "fired_success must be true when all jobs succeed"
            );
        });
    }

    #[test]
    fn test_batch_fired_death_on_first_dead_job() {
        // fired_death is set when dead transitions from 0 to 1 (first death only).
        with_temp_kv("ntnt_phase2_fired_death.db", |kv| {
            let batch_id = "test-batch-death";

            // 3 jobs pending.
            let meta = build_batch_meta(batch_id, "death-batch", "0", "sealed", 3, 3);
            kv::kv_set(
                kv,
                &format!("jobs:batch:{}", batch_id),
                &Value::Map(meta),
                None,
            )
            .unwrap();
            init_batch_counters(kv, batch_id, 3);

            // First death — should set fired_death.
            update_batch_on_terminal(kv, &batch_job_data("job-die", batch_id), "job-die", "dead")
                .unwrap();
            let after_first = read_batch_meta(kv, batch_id);
            assert!(
                matches!(after_first.get("fired_death"), Some(Value::Bool(true))),
                "fired_death must be true after first death"
            );
            assert!(
                matches!(after_first.get("dead"), Some(Value::Int(1))),
                "dead counter must be 1"
            );

            // Second death — fired_death must NOT be re-set (already true).
            update_batch_on_terminal(
                kv,
                &batch_job_data("job-die2", batch_id),
                "job-die2",
                "dead",
            )
            .unwrap();
            let after_second = read_batch_meta(kv, batch_id);
            assert!(
                matches!(after_second.get("dead"), Some(Value::Int(2))),
                "dead counter must be 2 after second death"
            );
            // fired_death stays true — not re-fired.
            assert!(
                matches!(after_second.get("fired_death"), Some(Value::Bool(true))),
                "fired_death must still be true (no duplicate)"
            );
        });
    }

    #[test]
    fn test_batch_counter_update_idempotency() {
        // The same terminal event processed twice must only update counters once.
        with_temp_kv("ntnt_phase2_idempotency.db", |kv| {
            let batch_id = "test-batch-idempotent";
            let job_id = "job-idem";

            let meta = build_batch_meta(batch_id, "idem-batch", "0", "sealed", 2, 2);
            kv::kv_set(
                kv,
                &format!("jobs:batch:{}", batch_id),
                &Value::Map(meta),
                None,
            )
            .unwrap();
            init_batch_counters(kv, batch_id, 2);

            let job_data = batch_job_data(job_id, batch_id);

            // Process the same terminal event twice.
            update_batch_on_terminal(kv, &job_data, job_id, "succeeded").unwrap();
            update_batch_on_terminal(kv, &job_data, job_id, "succeeded").unwrap();

            let final_meta = read_batch_meta(kv, batch_id);
            // pending decremented only once: 2 - 1 = 1
            assert!(
                matches!(final_meta.get("pending"), Some(Value::Int(1))),
                "pending must be 1 (decremented once, not twice)"
            );
            // succeeded incremented only once
            assert!(
                matches!(final_meta.get("succeeded"), Some(Value::Int(1))),
                "succeeded must be 1 (incremented once, not twice)"
            );
        });
    }

    #[test]
    fn test_batch_mixed_outcomes_no_fired_success() {
        // Mixed batch (some succeed, some die): on_complete fires but NOT on_success.
        with_temp_kv("ntnt_phase2_mixed.db", |kv| {
            let batch_id = "test-batch-mixed";

            // 2 jobs pending.
            let meta = build_batch_meta(batch_id, "mixed-batch", "0", "sealed", 2, 2);
            kv::kv_set(
                kv,
                &format!("jobs:batch:{}", batch_id),
                &Value::Map(meta),
                None,
            )
            .unwrap();
            init_batch_counters(kv, batch_id, 2);

            // One succeeds, one dies.
            update_batch_on_terminal(
                kv,
                &batch_job_data("job-ok", batch_id),
                "job-ok",
                "succeeded",
            )
            .unwrap();
            update_batch_on_terminal(kv, &batch_job_data("job-rip", batch_id), "job-rip", "dead")
                .unwrap();

            let final_meta = read_batch_meta(kv, batch_id);
            assert!(
                matches!(final_meta.get("pending"), Some(Value::Int(0))),
                "pending must be 0"
            );
            assert!(
                matches!(final_meta.get("succeeded"), Some(Value::Int(1))),
                "succeeded must be 1"
            );
            assert!(
                matches!(final_meta.get("dead"), Some(Value::Int(1))),
                "dead must be 1"
            );
            // on_complete fires because pending == 0.
            assert!(
                matches!(final_meta.get("fired_complete"), Some(Value::Bool(true))),
                "fired_complete must be true"
            );
            // on_success must NOT fire because dead > 0.
            assert!(
                !matches!(final_meta.get("fired_success"), Some(Value::Bool(true))),
                "fired_success must NOT be true when there are dead jobs"
            );
        });
    }

    #[test]
    fn test_batch_seal_failure_rolls_back_all_and_retries() {
        with_clean_runtime(|| {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("seal.db");
            *JOB_RUNTIME.kv_url.lock().unwrap() = file.to_str().unwrap().into();
            let kv = runtime_kv();
            let b = batch_boundary::buffered(&[1, 2]);
            let bid = batch_id_from_handle(&b);
            let conn = rusqlite::Connection::open(file).unwrap();
            conn.execute_batch("CREATE TRIGGER reject_second BEFORE INSERT ON _kv
                WHEN NEW.key GLOB 'jobs:data:*' AND EXISTS (SELECT 1 FROM _kv WHERE key GLOB 'jobs:data:*')
                BEGIN SELECT RAISE(ABORT, 'second member rejected'); END;").unwrap();
            let seal = |b: &Value| get_fn(&init(), "seal")(std::slice::from_ref(b));
            assert!(seal(&b).is_err());
            assert!(kv::kv_list(&kv, Some("jobs:")).unwrap().is_empty());
            conn.execute_batch("DROP TRIGGER reject_second").unwrap();
            seal(&b).unwrap();
            seal(&b).unwrap();
            assert_eq!(batch_job_ids(&kv, &bid).len(), 2);
            batch_boundary::check_counts(&bid, 2, 2);
        });
    }

    #[test]
    fn test_batch_callback_job_enqueued() {
        // Verify that _BatchCallback jobs are actually written to KV when
        // a batch completes (not just that counters update correctly).
        with_temp_kv("ntnt_phase2_callback_enqueue.db", |kv| {
            let batch_id = "test-batch-callback";
            let meta = build_batch_meta(batch_id, "cb-test", "0", "sealed", 1, 1);
            kv::kv_set(
                kv,
                &format!("jobs:batch:{}", batch_id),
                &Value::Map(meta),
                None,
            )
            .unwrap();
            init_batch_counters(kv, batch_id, 1);

            JOB_RUNTIME
                .register_job(test_job_def("ProcessRow", "imports"))
                .unwrap();

            let job_data = batch_job_data("job-cb", batch_id);
            update_batch_on_terminal(kv, &job_data, "job-cb", "succeeded").unwrap();

            // on_complete callback job should exist in KV.
            let cb_complete_key = format!("jobs:data:cb-{}-on_complete", batch_id);
            let cb_data = kv::kv_get(kv, &cb_complete_key).unwrap();
            assert!(
                matches!(cb_data, Value::Map(_)),
                "on_complete callback job must be enqueued in KV"
            );

            // on_success callback job should also exist (1 job, 1 succeeded).
            let cb_success_key = format!("jobs:data:cb-{}-on_success", batch_id);
            let cb_data = kv::kv_get(kv, &cb_success_key).unwrap();
            assert!(
                matches!(cb_data, Value::Map(_)),
                "on_success callback job must be enqueued in KV"
            );

            // Calling again should be a no-op (idempotent via done-set).
            update_batch_on_terminal(kv, &job_data, "job-cb", "succeeded").unwrap();
            // No duplicate pending keys — count pending keys for the callback
            let pending_keys = kv::kv_list(kv, Some("jobs:pending:")).unwrap_or_default();
            let cb_pending_count = pending_keys
                .iter()
                .filter(|k| k.contains(&format!("cb-{}", batch_id)))
                .count();
            assert!(
                cb_pending_count <= 2,
                "callback pending keys must not duplicate (got {})",
                cb_pending_count
            );
        });
    }

    #[test]
    fn test_batch_seal_through_terminal_integration() {
        // End-to-end: seal() → terminal transition → counters + callbacks correct.
        // Does NOT use init_batch_counters — seal() must initialize them.
        with_temp_kv("ntnt_phase2_seal_through.db", |kv| {
            JOB_RUNTIME
                .register_job(test_job_def("ProcessRow", "imports"))
                .unwrap();
            let module = init();
            let batch_fn = get_fn(&module, "batch");
            let enqueue_fn = get_fn(&module, "enqueue");
            let seal_fn = get_fn(&module, "seal");

            let handle = batch_fn(&[Value::String("seal-through".to_string())]).unwrap();
            let bid = match &handle {
                Value::Map(m) => match m.get("_batch_id") {
                    Some(Value::String(s)) => s.clone(),
                    _ => panic!("no _batch_id"),
                },
                _ => panic!("not a map"),
            };

            // Enqueue 2 jobs and seal.
            for i in 0..2 {
                let mut p = HashMap::new();
                p.insert("x".to_string(), Value::Int(i));
                enqueue_fn(&[
                    handle.clone(),
                    Value::String("ProcessRow".to_string()),
                    Value::Map(p),
                ])
                .unwrap();
            }
            seal_fn(std::slice::from_ref(&handle)).unwrap();

            let pending = get_batch_detail(&bid).unwrap()["pending"].clone();
            assert!(
                matches!(pending, Value::Int(2)),
                "seal() must initialize pending counter to 2"
            );

            // Simulate both jobs completing.
            let job_ids = batch_job_ids(kv, &bid);
            assert_eq!(
                job_ids.len(),
                2,
                "expected 2 job data entries for batch {}",
                bid
            );

            for jid in &job_ids {
                let jd = match kv::kv_get(kv, &format!("jobs:data:{}", jid)).unwrap() {
                    Value::Map(m) => m,
                    _ => panic!("expected map for job {}", jid),
                };
                batch_boundary::finish(kv, &jd, jid);
            }

            // Batch should now be complete with correct counters.
            let meta = read_batch_meta(kv, &bid);
            assert!(
                matches!(meta.get("pending"), Some(Value::Int(0))),
                "pending must be 0"
            );
            assert!(
                matches!(meta.get("succeeded"), Some(Value::Int(2))),
                "succeeded must be 2"
            );
            assert!(
                matches!(meta.get("status"), Some(Value::String(s)) if s == "complete"),
                "status must be complete"
            );
            assert!(
                matches!(meta.get("fired_success"), Some(Value::Bool(true))),
                "fired_success must be true"
            );
        });
    }

    // ── batch_id() thread-local tests ─────────────────────────────────────────

    #[test]
    fn test_batch_id_returns_none_outside_job() {
        with_clean_runtime(|| {
            let module = init();
            let batch_id_fn = get_fn(&module, "batch_id");
            let result = batch_id_fn(&[]).unwrap();
            assert!(
                matches!(result, Value::EnumValue { ref variant, .. } if variant == "None"),
                "batch_id() must return None outside a job perform block"
            );
        });
    }

    #[test]
    fn test_batch_id_returns_id_inside_batch_job() {
        with_clean_runtime(|| {
            let module = init();
            let batch_id_fn = get_fn(&module, "batch_id");

            CURRENT_BATCH_ID.with(|c| *c.borrow_mut() = Some("test-batch-123".to_string()));
            let _guard = BatchIdGuard;

            let result = batch_id_fn(&[]).unwrap();
            match result {
                Value::EnumValue {
                    ref variant,
                    ref values,
                    ..
                } if variant == "Some" && values.len() == 1 => match &values[0] {
                    Value::String(s) => assert_eq!(s, "test-batch-123"),
                    other => panic!("batch_id() Some must wrap String, got {:?}", other),
                },
                _ => panic!(
                    "batch_id() must return Some(String) inside a batch job, got {:?}",
                    result
                ),
            }
        });
    }

    #[test]
    fn test_batch_id_cleared_after_job_execution() {
        with_clean_runtime(|| {
            let module = init();
            let batch_id_fn = get_fn(&module, "batch_id");

            {
                CURRENT_BATCH_ID.with(|c| *c.borrow_mut() = Some("batch-abc".to_string()));
                let _guard = BatchIdGuard;
            }

            let result = batch_id_fn(&[]).unwrap();
            assert!(
                matches!(result, Value::EnumValue { ref variant, .. } if variant == "None"),
                "batch_id() must return None after guard drops"
            );
        });
    }

    #[test]
    fn test_batch_id_none_for_non_batch_job() {
        with_clean_runtime(|| {
            let module = init();
            let batch_id_fn = get_fn(&module, "batch_id");

            {
                CURRENT_BATCH_ID.with(|c| *c.borrow_mut() = Some("batch-xyz".to_string()));
                let _guard = BatchIdGuard;
            }
            {
                CURRENT_BATCH_ID.with(|c| *c.borrow_mut() = None);
                let _guard = BatchIdGuard;

                let result = batch_id_fn(&[]).unwrap();
                assert!(
                    matches!(result, Value::EnumValue { ref variant, .. } if variant == "None"),
                    "batch_id() must return None for non-batch job"
                );
            }
        });
    }

    #[test]
    fn test_batch_id_cleared_on_panic() {
        with_clean_runtime(|| {
            let module = init();
            let batch_id_fn = get_fn(&module, "batch_id");

            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                CURRENT_BATCH_ID.with(|c| *c.borrow_mut() = Some("panic-batch".to_string()));
                let _guard = BatchIdGuard;
                panic!("simulated panic in perform block");
            }));
            assert!(result.is_err(), "should have caught panic");

            let result = batch_id_fn(&[]).unwrap();
            assert!(
                matches!(result, Value::EnumValue { ref variant, .. } if variant == "None"),
                "batch_id() must return None after panic (guard cleanup)"
            );
        });
    }

    #[test]
    fn test_batch_id_available_in_on_failure() {
        with_clean_runtime(|| {
            let module = init();
            let batch_id_fn = get_fn(&module, "batch_id");

            CURRENT_BATCH_ID.with(|c| *c.borrow_mut() = Some("failure-batch".to_string()));
            let _guard = BatchIdGuard;

            let result1 = batch_id_fn(&[]).unwrap();
            match &result1 {
                Value::EnumValue {
                    variant, values, ..
                } if variant == "Some" && values.len() == 1 => match &values[0] {
                    Value::String(s) => assert_eq!(s, "failure-batch"),
                    other => panic!("batch_id() Some must wrap String, got {:?}", other),
                },
                _ => panic!("batch_id() must return Some(String), got {:?}", result1),
            }

            let result2 = batch_id_fn(&[]).unwrap();
            match &result2 {
                Value::EnumValue {
                    variant, values, ..
                } if variant == "Some" && values.len() == 1 => match &values[0] {
                    Value::String(s) => assert_eq!(s, "failure-batch"),
                    other => panic!("batch_id() Some must wrap String, got {:?}", other),
                },
                _ => panic!(
                    "batch_id() must still return Some(String) in on_failure context, got {:?}",
                    result2
                ),
            }
        });
    }

    #[test]
    fn test_total_counter_initialized_at_seal() {
        with_temp_kv("ntnt_total_counter_seal_test.db", |_kv| {
            JOB_RUNTIME
                .register_job(test_job_def("ProcessRow", "imports"))
                .unwrap();
            let module = init();
            let batch_fn = get_fn(&module, "batch");
            let enqueue_fn = get_fn(&module, "enqueue");
            let seal_fn = get_fn(&module, "seal");

            let handle = batch_fn(&[Value::String("total-ctr-test".to_string())]).unwrap();
            for i in 0..5 {
                let mut payload = HashMap::new();
                payload.insert("x".to_string(), Value::Int(i));
                enqueue_fn(&[
                    handle.clone(),
                    Value::String("ProcessRow".to_string()),
                    Value::Map(payload),
                ])
                .unwrap();
            }
            seal_fn(std::slice::from_ref(&handle)).unwrap();

            let bid = match &handle {
                Value::Map(m) => match m.get("_batch_id") {
                    Some(Value::String(s)) => s.clone(),
                    _ => panic!("no _batch_id"),
                },
                _ => panic!("not a map"),
            };
            let total = get_batch_detail(&bid).unwrap()["total"].clone();
            assert!(
                matches!(total, Value::Int(5)),
                "counter:total must be 5 after sealing 5 jobs, got {:?}",
                total
            );
        });
    }

    #[test]
    fn test_batch_status_includes_total_counter() {
        with_temp_kv("ntnt_batch_status_total_test.db", |_kv| {
            JOB_RUNTIME
                .register_job(test_job_def("ProcessRow", "imports"))
                .unwrap();
            let module = init();
            let batch_fn = get_fn(&module, "batch");
            let enqueue_fn = get_fn(&module, "enqueue");
            let seal_fn = get_fn(&module, "seal");
            let status_fn = get_fn(&module, "batch_status");

            let handle = batch_fn(&[Value::String("status-total-test".to_string())]).unwrap();
            for i in 0..3 {
                let mut payload = HashMap::new();
                payload.insert("x".to_string(), Value::Int(i));
                enqueue_fn(&[
                    handle.clone(),
                    Value::String("ProcessRow".to_string()),
                    Value::Map(payload),
                ])
                .unwrap();
            }
            seal_fn(std::slice::from_ref(&handle)).unwrap();

            let status = status_fn(std::slice::from_ref(&handle)).unwrap();
            let status_map = match status {
                Value::EnumValue { ref values, .. } => match values.first() {
                    Some(Value::Map(m)) => m.clone(),
                    _ => panic!("expected map in Ok, got {:?}", values),
                },
                _ => panic!("expected Ok variant"),
            };
            assert!(
                matches!(status_map.get("total"), Some(Value::Int(3))),
                "batch_status total must be 3 (from counter), got {:?}",
                status_map.get("total")
            );
        });
    }

    #[test]
    fn test_closed_flag_set_on_completion() {
        with_temp_kv("ntnt_closed_flag_test.db", |kv| {
            JOB_RUNTIME
                .register_job(test_job_def("ProcessRow", "imports"))
                .unwrap();
            let module = init();
            let batch_fn = get_fn(&module, "batch");
            let enqueue_fn = get_fn(&module, "enqueue");
            let seal_fn = get_fn(&module, "seal");

            let handle = batch_fn(&[Value::String("closed-flag-test".to_string())]).unwrap();
            let mut payload = HashMap::new();
            payload.insert("x".to_string(), Value::Int(1));
            enqueue_fn(&[
                handle.clone(),
                Value::String("ProcessRow".to_string()),
                Value::Map(payload),
            ])
            .unwrap();
            seal_fn(std::slice::from_ref(&handle)).unwrap();

            let bid = match &handle {
                Value::Map(m) => match m.get("_batch_id") {
                    Some(Value::String(s)) => s.clone(),
                    _ => panic!("no _batch_id"),
                },
                _ => panic!("not a map"),
            };

            let job_ids = batch_job_ids(kv, &bid);
            let job_id = job_ids
                .into_iter()
                .next()
                .expect("should find a non-callback job");

            let job_data =
                match kv::kv_get(&runtime_kv(), &format!("jobs:data:{}", job_id)).unwrap() {
                    Value::Map(m) => m,
                    _ => panic!("expected map"),
                };

            batch_boundary::finish(&runtime_kv(), &job_data, &job_id);

            let closed = get_batch_detail(&bid).unwrap()["closed"].clone();
            assert!(
                matches!(closed, Value::Bool(true)),
                "closed flag must be set after batch completion"
            );
        });
    }

    #[test]
    fn unsettled_summary_outlives_legacy_ttl() {
        with_temp_kv("ntnt_seal_ttl_meta_test.db", |_kv| {
            JOB_RUNTIME
                .register_job(test_job_def("ProcessRow", "imports"))
                .unwrap();
            let module = init();
            let batch_fn = get_fn(&module, "batch");
            let enqueue_fn = get_fn(&module, "enqueue");
            let seal_fn = get_fn(&module, "seal");

            let handle = batch_fn(&[Value::String("ttl-meta-test".to_string())]).unwrap();
            let mut payload = HashMap::new();
            payload.insert("x".to_string(), Value::Int(1));
            enqueue_fn(&[
                handle.clone(),
                Value::String("ProcessRow".to_string()),
                Value::Map(payload),
            ])
            .unwrap();
            seal_fn(std::slice::from_ref(&handle)).unwrap();

            let bid = match &handle {
                Value::Map(m) => match m.get("_batch_id") {
                    Some(Value::String(s)) => s.clone(),
                    _ => panic!("no _batch_id"),
                },
                _ => panic!("not a map"),
            };
            let meta_key = format!("jobs:batch:{}", bid);
            assert!(kv::kv_ttl(&runtime_kv(), &meta_key).unwrap().is_none());
            kv::set_sqlite_test_time(&runtime_kv(), 4_000_000_000);
            batch_boundary::check_counts(&bid, 1, 1);
        });
    }

    #[test]
    fn current_batch_reads_do_not_overlay_split_counters() {
        with_temp_kv("batch-view", |h| {
            let b = batch_boundary::buffered(&[1]);
            let id = batch_id_from_handle(&b);
            get_fn(&init(), "seal")(std::slice::from_ref(&b)).unwrap();
            assert!(kv::kv_list(h, Some(&format!("jobs:batch:{id}:counter:")))
                .unwrap()
                .is_empty());
            kv::kv_set(
                h,
                &format!("jobs:batch:{id}:counter:pending"),
                &Value::Int(9),
                None,
            )
            .unwrap();
            let Value::EnumValue { values, .. } = get_fn(&init(), "batch_status")(&[b]).unwrap()
            else {
                panic!()
            };
            let Value::Map(native) = &values[0] else {
                panic!()
            };
            let list = list_batches(ListBatchesOpts {
                status: None,
                limit: 1,
            })
            .unwrap();
            for m in [native, &list[0], &get_batch_detail(&id).unwrap()] {
                assert!(matches!(m["pending"], Value::Int(1)));
            }
        });
    }

    #[test]
    fn test_completion_shortens_ttl_to_24h() {
        with_temp_kv("ntnt_completion_ttl_test.db", |kv| {
            JOB_RUNTIME
                .register_job(test_job_def("ProcessRow", "imports"))
                .unwrap();
            let module = init();
            let batch_fn = get_fn(&module, "batch");
            let enqueue_fn = get_fn(&module, "enqueue");
            let seal_fn = get_fn(&module, "seal");

            let handle = batch_fn(&[Value::String("completion-ttl-test".to_string())]).unwrap();
            let mut payload = HashMap::new();
            payload.insert("x".to_string(), Value::Int(1));
            enqueue_fn(&[
                handle.clone(),
                Value::String("ProcessRow".to_string()),
                Value::Map(payload),
            ])
            .unwrap();
            seal_fn(std::slice::from_ref(&handle)).unwrap();

            let bid = match &handle {
                Value::Map(m) => match m.get("_batch_id") {
                    Some(Value::String(s)) => s.clone(),
                    _ => panic!("no _batch_id"),
                },
                _ => panic!("not a map"),
            };

            let job_ids = batch_job_ids(kv, &bid);
            let job_id = job_ids.into_iter().next().expect("should find a job");
            let job_data =
                match kv::kv_get(&runtime_kv(), &format!("jobs:data:{}", job_id)).unwrap() {
                    Value::Map(m) => m,
                    _ => panic!("expected map"),
                };
            batch_boundary::finish(&runtime_kv(), &job_data, &job_id);

            let meta_key = format!("jobs:batch:{}", bid);
            let twenty_four_hours = 24 * 3600;
            let meta_ttl = kv::kv_ttl(&runtime_kv(), &meta_key).unwrap();
            match meta_ttl {
                Some(t) => assert!(
                    t > twenty_four_hours - 60 && t <= twenty_four_hours,
                    "metadata TTL should be ~24h after completion, got {}s",
                    t
                ),
                None => panic!("metadata should have TTL after completion"),
            }

            assert!(matches!(
                get_batch_detail(&bid).unwrap()["closed"],
                Value::Bool(true)
            ));
        });
    }

    #[test]
    fn closure_expires_with_the_summary() {
        with_temp_kv("ntnt_closed_flag_ttl_test.db", |kv| {
            JOB_RUNTIME
                .register_job(test_job_def("ProcessRow", "imports"))
                .unwrap();
            let module = init();
            let batch_fn = get_fn(&module, "batch");
            let enqueue_fn = get_fn(&module, "enqueue");
            let seal_fn = get_fn(&module, "seal");

            let handle = batch_fn(&[Value::String("closed-ttl-test".to_string())]).unwrap();
            let mut payload = HashMap::new();
            payload.insert("x".to_string(), Value::Int(1));
            enqueue_fn(&[
                handle.clone(),
                Value::String("ProcessRow".to_string()),
                Value::Map(payload),
            ])
            .unwrap();
            seal_fn(std::slice::from_ref(&handle)).unwrap();

            let bid = match &handle {
                Value::Map(m) => match m.get("_batch_id") {
                    Some(Value::String(s)) => s.clone(),
                    _ => panic!("no _batch_id"),
                },
                _ => panic!("not a map"),
            };

            let job_ids = batch_job_ids(kv, &bid);
            let job_id = job_ids.into_iter().next().expect("should find a job");
            let job_data =
                match kv::kv_get(&runtime_kv(), &format!("jobs:data:{}", job_id)).unwrap() {
                    Value::Map(m) => m,
                    _ => panic!("expected map"),
                };
            batch_boundary::finish(&runtime_kv(), &job_data, &job_id);

            // Closure belongs to the same record and expires with it.
            let key = format!("jobs:batch:{bid}");
            assert!(matches!(
                get_batch_detail(&bid).unwrap()["closed"],
                Value::Bool(true)
            ));
            kv::kv_expire(kv, &key, -1).unwrap();
            assert!(get_batch_detail(&bid).is_err());
        });
    }

    #[test]
    fn test_empty_batch_gets_24h_ttl() {
        with_temp_kv("ntnt_empty_batch_ttl_test.db", |_kv| {
            let module = init();
            let batch_fn = get_fn(&module, "batch");
            let seal_fn = get_fn(&module, "seal");

            let handle = batch_fn(&[Value::String("empty-ttl-test".to_string())]).unwrap();
            seal_fn(std::slice::from_ref(&handle)).unwrap();

            let bid = match &handle {
                Value::Map(m) => match m.get("_batch_id") {
                    Some(Value::String(s)) => s.clone(),
                    _ => panic!("no _batch_id"),
                },
                _ => panic!("not a map"),
            };
            let meta_key = format!("jobs:batch:{}", bid);
            let twenty_four_hours = 24 * 3600;
            let ttl = kv::kv_ttl(&runtime_kv(), &meta_key).unwrap();
            match ttl {
                Some(t) => assert!(
                    t > twenty_four_hours - 60 && t <= twenty_four_hours,
                    "empty batch metadata TTL should be ~24h, got {}s",
                    t
                ),
                None => panic!("empty batch metadata should have 24h TTL"),
            }
        });
    }

    #[test]
    fn test_only_one_worker_fires_callbacks() {
        with_temp_kv("ntnt_one_worker_callbacks_test.db", |kv| {
            JOB_RUNTIME
                .register_job(test_job_def("ProcessRow", "imports"))
                .unwrap();
            let module = init();
            let batch_fn = get_fn(&module, "batch");
            let enqueue_fn = get_fn(&module, "enqueue");
            let seal_fn = get_fn(&module, "seal");

            let handle = batch_fn(&[Value::String("one-worker-test".to_string())]).unwrap();
            for i in 0..2 {
                let mut payload = HashMap::new();
                payload.insert("x".to_string(), Value::Int(i));
                enqueue_fn(&[
                    handle.clone(),
                    Value::String("ProcessRow".to_string()),
                    Value::Map(payload),
                ])
                .unwrap();
            }
            seal_fn(std::slice::from_ref(&handle)).unwrap();

            let bid = match &handle {
                Value::Map(m) => match m.get("_batch_id") {
                    Some(Value::String(s)) => s.clone(),
                    _ => panic!("no _batch_id"),
                },
                _ => panic!("not a map"),
            };

            let job_ids = batch_job_ids(kv, &bid);
            assert_eq!(job_ids.len(), 2);

            let job_data_1 =
                match kv::kv_get(&runtime_kv(), &format!("jobs:data:{}", job_ids[0])).unwrap() {
                    Value::Map(m) => m,
                    _ => panic!("expected map"),
                };
            batch_boundary::finish(&runtime_kv(), &job_data_1, &job_ids[0]);

            let job_data_2 =
                match kv::kv_get(&runtime_kv(), &format!("jobs:data:{}", job_ids[1])).unwrap() {
                    Value::Map(m) => m,
                    _ => panic!("expected map"),
                };
            batch_boundary::finish(&runtime_kv(), &job_data_2, &job_ids[1]);

            let cb_keys = kv::kv_list(&runtime_kv(), Some(&format!("jobs:data:cb-{}", bid)))
                .unwrap_or_default();
            let complete_cbs: Vec<&String> = cb_keys
                .iter()
                .filter(|k| k.contains("on_complete"))
                .collect();
            assert!(
                complete_cbs.len() <= 1,
                "at most one on_complete callback should be enqueued, got {}",
                complete_cbs.len()
            );
        });
    }

    #[test]
    fn test_enqueue_into_rejects_invalid_batch_id() {
        with_temp_kv("ntnt_enqueue_into_invalid_test.db", |_kv| {
            JOB_RUNTIME
                .register_job(test_job_def("ProcessRow", "imports"))
                .unwrap();
            let module = init();
            let enqueue_into_fn = get_fn(&module, "enqueue_into");

            let result = enqueue_into_fn(&[
                Value::String("nonexistent-batch-id".to_string()),
                Value::String("ProcessRow".to_string()),
                Value::Map(HashMap::new()),
            ]);
            assert!(
                result.is_err(),
                "enqueue_into with invalid batch_id must error"
            );
            let err_msg = format!("{}", result.unwrap_err());
            assert!(
                err_msg.contains("not found"),
                "error must mention 'not found', got: {}",
                err_msg
            );
        });
    }

    #[test]
    fn test_enqueue_into_rejects_unknown_job_type() {
        with_temp_kv("ntnt_enqueue_into_unknown_type_test.db", |_kv| {
            JOB_RUNTIME
                .register_job(test_job_def("ProcessRow", "imports"))
                .unwrap();
            let module = init();
            let batch_fn = get_fn(&module, "batch");
            let enqueue_fn = get_fn(&module, "enqueue");
            let seal_fn = get_fn(&module, "seal");
            let enqueue_into_fn = get_fn(&module, "enqueue_into");

            let handle = batch_fn(&[Value::String("unknown-type-test".to_string())]).unwrap();
            let mut p = HashMap::new();
            p.insert("x".to_string(), Value::Int(1));
            enqueue_fn(&[
                handle.clone(),
                Value::String("ProcessRow".to_string()),
                Value::Map(p),
            ])
            .unwrap();
            seal_fn(std::slice::from_ref(&handle)).unwrap();

            let bid = match &handle {
                Value::Map(m) => match m.get("_batch_id") {
                    Some(Value::String(s)) => s.clone(),
                    _ => panic!("no _batch_id"),
                },
                _ => panic!("not a map"),
            };

            let result = enqueue_into_fn(&[
                Value::String(bid),
                Value::String("NonExistentJob".to_string()),
                Value::Map(HashMap::new()),
            ]);
            assert!(
                result.is_err(),
                "enqueue_into with unknown job type must error"
            );
        });
    }

    #[test]
    fn test_enqueue_into_writes_job_and_increments_counters() {
        with_temp_kv("ntnt_enqueue_into_counters_test.db", |kv| {
            JOB_RUNTIME
                .register_job(test_job_def("ProcessRow", "imports"))
                .unwrap();
            let module = init();
            let batch_fn = get_fn(&module, "batch");
            let enqueue_fn = get_fn(&module, "enqueue");
            let seal_fn = get_fn(&module, "seal");
            let enqueue_into_fn = get_fn(&module, "enqueue_into");

            let handle = batch_fn(&[Value::String("dynamic-add-test".to_string())]).unwrap();
            let mut payload = HashMap::new();
            payload.insert("x".to_string(), Value::Int(1));
            enqueue_fn(&[
                handle.clone(),
                Value::String("ProcessRow".to_string()),
                Value::Map(payload),
            ])
            .unwrap();
            seal_fn(std::slice::from_ref(&handle)).unwrap();

            let bid = match &handle {
                Value::Map(m) => match m.get("_batch_id") {
                    Some(Value::String(s)) => s.clone(),
                    _ => panic!("no _batch_id"),
                },
                _ => panic!("not a map"),
            };
            assert!(matches!(
                get_batch_detail(&bid).unwrap()["total"].clone(),
                Value::Int(1)
            ));
            assert!(matches!(
                get_batch_detail(&bid).unwrap()["pending"].clone(),
                Value::Int(1)
            ));

            let mut payload2 = HashMap::new();
            payload2.insert("x".to_string(), Value::Int(2));
            let result = enqueue_into_fn(&[
                Value::String(bid.clone()),
                Value::String("ProcessRow".to_string()),
                Value::Map(payload2),
            ])
            .unwrap();
            assert!(
                matches!(result, Value::EnumValue { ref variant, .. } if variant == "Ok"),
                "enqueue_into must return Ok"
            );

            assert!(
                matches!(
                    get_batch_detail(&bid).unwrap()["total"].clone(),
                    Value::Int(2)
                ),
                "total should be 2"
            );
            assert!(
                matches!(
                    get_batch_detail(&bid).unwrap()["pending"].clone(),
                    Value::Int(2)
                ),
                "pending should be 2"
            );

            let job_ids = batch_job_ids(kv, &bid);
            assert_eq!(job_ids.len(), 2, "should have 2 jobs in KV");
        });
    }

    #[test]
    fn test_enqueue_into_returns_job_id() {
        with_temp_kv("ntnt_enqueue_into_returns_id_test.db", |_kv| {
            JOB_RUNTIME
                .register_job(test_job_def("ProcessRow", "imports"))
                .unwrap();
            let module = init();
            let batch_fn = get_fn(&module, "batch");
            let enqueue_fn = get_fn(&module, "enqueue");
            let seal_fn = get_fn(&module, "seal");
            let enqueue_into_fn = get_fn(&module, "enqueue_into");

            let handle = batch_fn(&[Value::String("returns-id-test".to_string())]).unwrap();
            let mut p = HashMap::new();
            p.insert("x".to_string(), Value::Int(1));
            enqueue_fn(&[
                handle.clone(),
                Value::String("ProcessRow".to_string()),
                Value::Map(p),
            ])
            .unwrap();
            seal_fn(std::slice::from_ref(&handle)).unwrap();

            let bid = match &handle {
                Value::Map(m) => match m.get("_batch_id") {
                    Some(Value::String(s)) => s.clone(),
                    _ => panic!("no _batch_id"),
                },
                _ => panic!("not a map"),
            };

            let result = enqueue_into_fn(&[
                Value::String(bid),
                Value::String("ProcessRow".to_string()),
                Value::Map(HashMap::new()),
            ])
            .unwrap();

            match result {
                Value::EnumValue {
                    ref variant,
                    ref values,
                    ..
                } => {
                    assert_eq!(variant, "Ok");
                    assert!(
                        matches!(values.first(), Some(Value::String(_))),
                        "enqueue_into must return Ok(String(job_id))"
                    );
                }
                _ => panic!("expected EnumValue Ok"),
            }
        });
    }

    #[test]
    fn test_enqueue_into_rejects_complete_batch() {
        with_temp_kv("ntnt_enqueue_into_complete_test.db", |kv| {
            JOB_RUNTIME
                .register_job(test_job_def("ProcessRow", "imports"))
                .unwrap();
            let module = init();
            let batch_fn = get_fn(&module, "batch");
            let enqueue_fn = get_fn(&module, "enqueue");
            let seal_fn = get_fn(&module, "seal");
            let enqueue_into_fn = get_fn(&module, "enqueue_into");

            let handle = batch_fn(&[Value::String("complete-reject-test".to_string())]).unwrap();
            let mut p = HashMap::new();
            p.insert("x".to_string(), Value::Int(1));
            enqueue_fn(&[
                handle.clone(),
                Value::String("ProcessRow".to_string()),
                Value::Map(p),
            ])
            .unwrap();
            seal_fn(std::slice::from_ref(&handle)).unwrap();

            let bid = match &handle {
                Value::Map(m) => match m.get("_batch_id") {
                    Some(Value::String(s)) => s.clone(),
                    _ => panic!("no _batch_id"),
                },
                _ => panic!("not a map"),
            };

            let job_ids = batch_job_ids(kv, &bid);
            let job_id = job_ids.into_iter().next().expect("should find a job");
            let job_data =
                match kv::kv_get(&runtime_kv(), &format!("jobs:data:{}", job_id)).unwrap() {
                    Value::Map(m) => m,
                    _ => panic!("expected map"),
                };
            batch_boundary::finish(&runtime_kv(), &job_data, &job_id);

            let result = enqueue_into_fn(&[
                Value::String(bid),
                Value::String("ProcessRow".to_string()),
                Value::Map(HashMap::new()),
            ]);
            assert!(result.is_err(), "enqueue_into to complete batch must error");
            let err_msg = format!("{}", result.unwrap_err());
            assert!(
                err_msg.contains("complete") || err_msg.contains("closing"),
                "error should mention complete or closing, got: {}",
                err_msg
            );
        });
    }

    #[test]
    fn test_enqueue_into_rejects_legacy_closed_flag() {
        with_temp_kv("ntnt_enqueue_into_closed_test.db", |_kv| {
            JOB_RUNTIME
                .register_job(test_job_def("ProcessRow", "imports"))
                .unwrap();
            let module = init();
            let enqueue_into_fn = get_fn(&module, "enqueue_into");
            let bid = "old-batch".to_string();
            let legacy = build_batch_meta(&bid, "closed", "0", "sealed", 1, 1);
            kv::kv_set(
                &runtime_kv(),
                &format!("jobs:batch:{bid}"),
                &Value::Map(legacy),
                None,
            )
            .unwrap();

            let closed_key = format!("jobs:batch:{}:closed", bid);
            kv::kv_set(&runtime_kv(), &closed_key, &Value::Bool(true), None).unwrap();

            let result = enqueue_into_fn(&[
                Value::String(bid),
                Value::String("ProcessRow".to_string()),
                Value::Map(HashMap::new()),
            ]);
            assert!(result.is_err(), "enqueue_into to closed batch must error");
            let err_msg = format!("{}", result.unwrap_err());
            assert!(
                err_msg.contains("closing"),
                "error should mention 'closing', got: {}",
                err_msg
            );
        });
    }

    #[test]
    fn test_legacy_batch_can_drain_during_sealing() {
        with_temp_kv("ntnt_enqueue_into_sealing_test.db", |_kv| {
            JOB_RUNTIME
                .register_job(test_job_def("ProcessRow", "imports"))
                .unwrap();
            let module = init();
            let enqueue_into_fn = get_fn(&module, "enqueue_into");

            let bid = "test-sealing-batch";
            let meta = build_batch_meta(bid, "sealing-test", "0", "sealing", 1, 1);
            kv::kv_set(
                &runtime_kv(),
                &format!("jobs:batch:{}", bid),
                &Value::Map(meta),
                None,
            )
            .unwrap();
            let cp = format!("jobs:batch:{}:counter", bid);
            for suffix in &["pending", "total", "succeeded", "dead", "cancelled"] {
                let val = if *suffix == "pending" || *suffix == "total" {
                    1
                } else {
                    0
                };
                kv::kv_set(
                    &runtime_kv(),
                    &format!("{}:{}", cp, suffix),
                    &Value::Int(val),
                    None,
                )
                .unwrap();
            }

            let result = enqueue_into_fn(&[
                Value::String(bid.to_string()),
                Value::String("ProcessRow".to_string()),
                Value::Map(HashMap::new()),
            ]);
            assert!(
                result.is_ok(),
                "enqueue_into during sealing should succeed, got: {:?}",
                result.err()
            );
        });
    }

    #[test]
    fn test_enqueue_into_allowed_when_sealed() {
        with_temp_kv("ntnt_enqueue_into_sealed_test.db", |_kv| {
            JOB_RUNTIME
                .register_job(test_job_def("ProcessRow", "imports"))
                .unwrap();
            let module = init();
            let batch_fn = get_fn(&module, "batch");
            let enqueue_fn = get_fn(&module, "enqueue");
            let seal_fn = get_fn(&module, "seal");
            let enqueue_into_fn = get_fn(&module, "enqueue_into");

            let handle = batch_fn(&[Value::String("sealed-add-test".to_string())]).unwrap();
            let mut p = HashMap::new();
            p.insert("x".to_string(), Value::Int(1));
            enqueue_fn(&[
                handle.clone(),
                Value::String("ProcessRow".to_string()),
                Value::Map(p),
            ])
            .unwrap();
            seal_fn(std::slice::from_ref(&handle)).unwrap();

            let bid = match &handle {
                Value::Map(m) => match m.get("_batch_id") {
                    Some(Value::String(s)) => s.clone(),
                    _ => panic!("no _batch_id"),
                },
                _ => panic!("not a map"),
            };

            let result = enqueue_into_fn(&[
                Value::String(bid),
                Value::String("ProcessRow".to_string()),
                Value::Map(HashMap::new()),
            ]);
            assert!(
                result.is_ok(),
                "enqueue_into on sealed batch should succeed, got: {:?}",
                result.err()
            );
        });
    }

    #[test]
    fn test_enqueue_into_dedup_does_not_increment_counts() {
        with_temp_kv("ntnt_enqueue_into_dedup_test.db", |_kv| {
            let mut opts = HashMap::new();
            opts.insert("unique".to_string(), JobOptionValue::Int(3600));
            JOB_RUNTIME
                .register_job(test_job_def_with_opts("UniqueJob", "default", opts))
                .unwrap();
            JOB_RUNTIME
                .register_job(test_job_def("ProcessRow", "imports"))
                .unwrap();
            let module = init();
            let batch_fn = get_fn(&module, "batch");
            let enqueue_fn = get_fn(&module, "enqueue");
            let seal_fn = get_fn(&module, "seal");
            let enqueue_into_fn = get_fn(&module, "enqueue_into");

            let handle = batch_fn(&[Value::String("dedup-rollback-test".to_string())]).unwrap();
            let mut p = HashMap::new();
            p.insert("x".to_string(), Value::Int(1));
            enqueue_fn(&[
                handle.clone(),
                Value::String("ProcessRow".to_string()),
                Value::Map(p),
            ])
            .unwrap();
            seal_fn(std::slice::from_ref(&handle)).unwrap();

            let bid = match &handle {
                Value::Map(m) => match m.get("_batch_id") {
                    Some(Value::String(s)) => s.clone(),
                    _ => panic!("no _batch_id"),
                },
                _ => panic!("not a map"),
            };

            // Initial: total=1, pending=1
            assert!(matches!(
                get_batch_detail(&bid).unwrap()["total"].clone(),
                Value::Int(1)
            ));
            assert!(matches!(
                get_batch_detail(&bid).unwrap()["pending"].clone(),
                Value::Int(1)
            ));

            // First unique job add — should succeed, counters go to 2
            let mut unique_payload = HashMap::new();
            unique_payload.insert("key".to_string(), Value::String("same".to_string()));
            enqueue_into_fn(&[
                Value::String(bid.clone()),
                Value::String("UniqueJob".to_string()),
                Value::Map(unique_payload.clone()),
            ])
            .unwrap();
            assert!(matches!(
                get_batch_detail(&bid).unwrap()["total"].clone(),
                Value::Int(2)
            ));
            assert!(matches!(
                get_batch_detail(&bid).unwrap()["pending"].clone(),
                Value::Int(2)
            ));

            // Second identical unique job — should dedup, counters should stay at 2
            enqueue_into_fn(&[
                Value::String(bid.clone()),
                Value::String("UniqueJob".to_string()),
                Value::Map(unique_payload),
            ])
            .unwrap();
            let total_after = get_batch_detail(&bid).unwrap()["total"].clone();
            let pending_after = get_batch_detail(&bid).unwrap()["pending"].clone();
            assert!(
                matches!(total_after, Value::Int(2)),
                "total should still be 2 after dedup, got {:?}",
                total_after
            );
            assert!(
                matches!(pending_after, Value::Int(2)),
                "pending should still be 2 after dedup, got {:?}",
                pending_after
            );
        });
    }

    #[test]
    fn test_dynamic_add_then_complete_fires_callbacks() {
        with_temp_kv("ntnt_dynamic_add_callbacks_test.db", |kv| {
            JOB_RUNTIME
                .register_job(test_job_def("ProcessRow", "imports"))
                .unwrap();
            let module = init();
            let batch_fn = get_fn(&module, "batch");
            let enqueue_fn = get_fn(&module, "enqueue");
            let seal_fn = get_fn(&module, "seal");
            let enqueue_into_fn = get_fn(&module, "enqueue_into");

            let handle = batch_fn(&[Value::String("dynamic-callback-test".to_string())]).unwrap();
            let mut p = HashMap::new();
            p.insert("x".to_string(), Value::Int(1));
            enqueue_fn(&[
                handle.clone(),
                Value::String("ProcessRow".to_string()),
                Value::Map(p),
            ])
            .unwrap();
            seal_fn(std::slice::from_ref(&handle)).unwrap();

            let bid = match &handle {
                Value::Map(m) => match m.get("_batch_id") {
                    Some(Value::String(s)) => s.clone(),
                    _ => panic!("no _batch_id"),
                },
                _ => panic!("not a map"),
            };

            let mut p2 = HashMap::new();
            p2.insert("x".to_string(), Value::Int(2));
            enqueue_into_fn(&[
                Value::String(bid.clone()),
                Value::String("ProcessRow".to_string()),
                Value::Map(p2),
            ])
            .unwrap();

            // Now total=2, pending=2. Complete both jobs.
            let job_ids = batch_job_ids(kv, &bid);
            assert_eq!(job_ids.len(), 2, "should have 2 jobs");

            let jd1 = match kv::kv_get(&runtime_kv(), &format!("jobs:data:{}", job_ids[0])).unwrap()
            {
                Value::Map(m) => m,
                _ => panic!("expected map"),
            };
            batch_boundary::finish(&runtime_kv(), &jd1, &job_ids[0]);

            assert!(
                matches!(
                    get_batch_detail(&bid).unwrap()["pending"].clone(),
                    Value::Int(1)
                ),
                "pending should be 1 after first completion"
            );

            let jd2 = match kv::kv_get(&runtime_kv(), &format!("jobs:data:{}", job_ids[1])).unwrap()
            {
                Value::Map(m) => m,
                _ => panic!("expected map"),
            };
            batch_boundary::finish(&runtime_kv(), &jd2, &job_ids[1]);

            let meta = match kv::kv_get(&runtime_kv(), &format!("jobs:batch:{}", bid)).unwrap() {
                Value::Map(m) => m,
                _ => panic!("expected metadata map"),
            };
            assert!(
                matches!(meta.get("status"), Some(Value::String(s)) if s == "complete"),
                "batch status should be complete"
            );
            assert!(
                matches!(meta.get("fired_complete"), Some(Value::Bool(true))),
                "fired_complete should be true"
            );
            assert!(
                matches!(meta.get("fired_success"), Some(Value::Bool(true))),
                "fired_success should be true"
            );

            let total = get_batch_detail(&bid).unwrap()["total"].clone();
            assert!(
                matches!(total, Value::Int(2)),
                "counter:total should be 2, got {:?}",
                total
            );
        });
    }

    #[test]
    fn test_on_success_uses_admitted_total() {
        with_temp_kv("ntnt_on_success_counter_total_test.db", |kv| {
            JOB_RUNTIME
                .register_job(test_job_def("ProcessRow", "imports"))
                .unwrap();
            let module = init();
            let batch_fn = get_fn(&module, "batch");
            let enqueue_fn = get_fn(&module, "enqueue");
            let seal_fn = get_fn(&module, "seal");
            let enqueue_into_fn = get_fn(&module, "enqueue_into");

            let handle = batch_fn(&[Value::String("success-counter-test".to_string())]).unwrap();
            let mut p = HashMap::new();
            p.insert("x".to_string(), Value::Int(1));
            enqueue_fn(&[
                handle.clone(),
                Value::String("ProcessRow".to_string()),
                Value::Map(p),
            ])
            .unwrap();
            seal_fn(std::slice::from_ref(&handle)).unwrap();

            let bid = match &handle {
                Value::Map(m) => match m.get("_batch_id") {
                    Some(Value::String(s)) => s.clone(),
                    _ => panic!("no _batch_id"),
                },
                _ => panic!("not a map"),
            };

            enqueue_into_fn(&[
                Value::String(bid.clone()),
                Value::String("ProcessRow".to_string()),
                Value::Map(HashMap::new()),
            ])
            .unwrap();

            let job_ids = batch_job_ids(kv, &bid);

            for jid in &job_ids {
                let jd = match kv::kv_get(&runtime_kv(), &format!("jobs:data:{}", jid)).unwrap() {
                    Value::Map(m) => m,
                    _ => panic!("expected map"),
                };
                batch_boundary::finish(&runtime_kv(), &jd, jid);
            }

            let meta = match kv::kv_get(&runtime_kv(), &format!("jobs:batch:{}", bid)).unwrap() {
                Value::Map(m) => m,
                _ => panic!("expected metadata"),
            };
            assert!(
                matches!(meta.get("fired_success"), Some(Value::Bool(true))),
                "on_success should fire — both admitted members succeeded"
            );
        });
    }

    #[test]
    fn test_total_counter_incremented_on_dynamic_add() {
        with_temp_kv("ntnt_total_counter_dynamic_test.db", |_kv| {
            JOB_RUNTIME
                .register_job(test_job_def("ProcessRow", "imports"))
                .unwrap();
            let module = init();
            let batch_fn = get_fn(&module, "batch");
            let enqueue_fn = get_fn(&module, "enqueue");
            let seal_fn = get_fn(&module, "seal");
            let enqueue_into_fn = get_fn(&module, "enqueue_into");

            let handle = batch_fn(&[Value::String("total-dynamic-test".to_string())]).unwrap();
            let mut p = HashMap::new();
            p.insert("x".to_string(), Value::Int(1));
            enqueue_fn(&[
                handle.clone(),
                Value::String("ProcessRow".to_string()),
                Value::Map(p),
            ])
            .unwrap();
            seal_fn(std::slice::from_ref(&handle)).unwrap();

            let bid = match &handle {
                Value::Map(m) => match m.get("_batch_id") {
                    Some(Value::String(s)) => s.clone(),
                    _ => panic!("no _batch_id"),
                },
                _ => panic!("not a map"),
            };

            for i in 0..3 {
                let mut pp = HashMap::new();
                pp.insert("y".to_string(), Value::Int(i));
                enqueue_into_fn(&[
                    Value::String(bid.clone()),
                    Value::String("ProcessRow".to_string()),
                    Value::Map(pp),
                ])
                .unwrap();
            }

            let total = get_batch_detail(&bid).unwrap()["total"].clone();
            assert!(
                matches!(total, Value::Int(4)),
                "counter:total should be 4 (1 sealed + 3 dynamic), got {:?}",
                total
            );
        });
    }

    #[test]
    fn test_nested_batch_via_callback() {
        with_temp_kv("ntnt_nested_batch_test.db", |kv| {
            JOB_RUNTIME
                .register_job(test_job_def("ProcessRow", "imports"))
                .unwrap();
            let module = init();
            let batch_fn = get_fn(&module, "batch");
            let enqueue_fn = get_fn(&module, "enqueue");
            let seal_fn = get_fn(&module, "seal");
            let status_fn = get_fn(&module, "batch_status");

            // Batch A: 1 job
            let handle_a = batch_fn(&[Value::String("parent-batch".to_string())]).unwrap();
            let mut p = HashMap::new();
            p.insert("x".to_string(), Value::Int(1));
            enqueue_fn(&[
                handle_a.clone(),
                Value::String("ProcessRow".to_string()),
                Value::Map(p),
            ])
            .unwrap();
            seal_fn(std::slice::from_ref(&handle_a)).unwrap();

            let bid_a = match &handle_a {
                Value::Map(m) => match m.get("_batch_id") {
                    Some(Value::String(s)) => s.clone(),
                    _ => panic!("no _batch_id"),
                },
                _ => panic!("not a map"),
            };

            // Complete batch A
            let job_ids_a = batch_job_ids(kv, &bid_a);
            let job_id_a = job_ids_a.into_iter().next().expect("should find a job");
            let jd_a = match kv::kv_get(&runtime_kv(), &format!("jobs:data:{}", job_id_a)).unwrap()
            {
                Value::Map(m) => m,
                _ => panic!("expected map"),
            };
            batch_boundary::finish(&runtime_kv(), &jd_a, &job_id_a);

            // Batch A is now complete. Simulate callback creating batch B.
            let handle_b = batch_fn(&[Value::String("child-batch".to_string())]).unwrap();
            let mut pb = HashMap::new();
            pb.insert("y".to_string(), Value::Int(2));
            enqueue_fn(&[
                handle_b.clone(),
                Value::String("ProcessRow".to_string()),
                Value::Map(pb),
            ])
            .unwrap();
            seal_fn(std::slice::from_ref(&handle_b)).unwrap();

            let bid_b = match &handle_b {
                Value::Map(m) => match m.get("_batch_id") {
                    Some(Value::String(s)) => s.clone(),
                    _ => panic!("no _batch_id"),
                },
                _ => panic!("not a map"),
            };

            // Batch B is independent
            let status_b = status_fn(&[Value::String(bid_b.clone())]).unwrap();
            let status_map = match status_b {
                Value::EnumValue { ref values, .. } => match values.first() {
                    Some(Value::Map(m)) => m.clone(),
                    _ => panic!("expected map"),
                },
                _ => panic!("expected Ok"),
            };
            assert!(
                matches!(status_map.get("status"), Some(Value::String(s)) if s == "sealed"),
                "child batch should be sealed"
            );
            assert!(
                matches!(status_map.get("total"), Some(Value::Int(1))),
                "child batch total should be 1"
            );

            // Batch A status is still complete
            let status_a = status_fn(&[Value::String(bid_a.clone())]).unwrap();
            let status_map_a = match status_a {
                Value::EnumValue { ref values, .. } => match values.first() {
                    Some(Value::Map(m)) => m.clone(),
                    _ => panic!("expected map"),
                },
                _ => panic!("expected Ok"),
            };
            assert!(
                matches!(status_map_a.get("status"), Some(Value::String(s)) if s == "complete"),
                "parent batch should still be complete"
            );
        });
    }

    /// Legacy batch compatibility: batches sealed before Phase 3 don't have
    /// counter:total. Verify that update_batch_on_terminal falls back to
    /// metadata total and initializes counter:total from it, so on_success
    /// fires correctly and batch_status reports the right total.
    #[test]
    fn test_legacy_batch_without_counter_total() {
        with_temp_kv("ntnt_legacy_batch_total_test.db", |_kv| {
            JOB_RUNTIME
                .register_job(test_job_def("ProcessRow", "imports"))
                .unwrap();

            // Simulate a Phase 1-2 batch: metadata with total=2, counter keys
            // for pending/succeeded/dead/cancelled but NO counter:total.
            let bid = "legacy-batch-test";
            let meta_key = format!("jobs:batch:{}", bid);
            let cp = format!("jobs:batch:{}:counter", bid);

            let meta = build_batch_meta(bid, "legacy-test", "0", "sealed", 2, 2);
            kv::kv_set(&runtime_kv(), &meta_key, &Value::Map(meta), None).unwrap();
            kv::kv_set(
                &runtime_kv(),
                &format!("{}:pending", cp),
                &Value::Int(2),
                None,
            )
            .unwrap();
            kv::kv_set(
                &runtime_kv(),
                &format!("{}:succeeded", cp),
                &Value::Int(0),
                None,
            )
            .unwrap();
            kv::kv_set(&runtime_kv(), &format!("{}:dead", cp), &Value::Int(0), None).unwrap();
            kv::kv_set(
                &runtime_kv(),
                &format!("{}:cancelled", cp),
                &Value::Int(0),
                None,
            )
            .unwrap();
            // Deliberately NOT setting counter:total — this is the legacy case.

            // Write two fake jobs with batch_id directly to KV
            let job1_id = "legacy-job-1";
            let job2_id = "legacy-job-2";
            for (jid, val) in &[(job1_id, 1), (job2_id, 2)] {
                let mut jdata = HashMap::new();
                jdata.insert("type".to_string(), Value::String("ProcessRow".to_string()));
                jdata.insert("status".to_string(), Value::String("pending".to_string()));
                jdata.insert("batch_id".to_string(), Value::String(bid.to_string()));
                jdata.insert("queue".to_string(), Value::String("imports".to_string()));
                jdata.insert(
                    "payload".to_string(),
                    Value::Map({
                        let mut p = HashMap::new();
                        p.insert("x".to_string(), Value::Int(*val));
                        p
                    }),
                );
                kv::kv_set(
                    &runtime_kv(),
                    &format!("jobs:data:{}", jid),
                    &Value::Map(jdata),
                    None,
                )
                .unwrap();
            }

            // Complete both jobs
            let jd1 = match kv::kv_get(&runtime_kv(), &format!("jobs:data:{}", job1_id)).unwrap() {
                Value::Map(m) => m,
                _ => panic!("expected map"),
            };
            update_batch_on_terminal(&runtime_kv(), &jd1, job1_id, "succeeded").unwrap();

            // After first completion, counter:total should have been initialized
            // from metadata (total_jobs=2), not 0.
            let total_after_first = kv::kv_get(&runtime_kv(), &format!("{}:total", cp)).unwrap();
            assert!(
                matches!(total_after_first, Value::Int(2)),
                "counter:total should be 2 (from metadata fallback), got {:?}",
                total_after_first
            );

            let jd2 = match kv::kv_get(&runtime_kv(), &format!("jobs:data:{}", job2_id)).unwrap() {
                Value::Map(m) => m,
                _ => panic!("expected map"),
            };
            update_batch_on_terminal(&runtime_kv(), &jd2, job2_id, "succeeded").unwrap();

            // After both complete, on_success should have fired
            let meta_after = match kv::kv_get(&runtime_kv(), &meta_key).unwrap() {
                Value::Map(m) => m,
                _ => panic!("expected metadata map"),
            };
            assert!(
                matches!(meta_after.get("fired_success"), Some(Value::Bool(true))),
                "on_success should fire for legacy batch — succeeded(2) == total(2)"
            );
            assert!(
                matches!(meta_after.get("fired_complete"), Some(Value::Bool(true))),
                "on_complete should fire for legacy batch"
            );
        });
    }
}
