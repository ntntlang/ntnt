//! Age-based history retention uses the KV backend's existing per-key TTL.
//! No job-history index, eviction queue, sweep or persisted policy is needed.
use super::*;

#[derive(Clone, Copy, PartialEq)]
pub(super) struct HistoryRetention {
    pub completed_secs: Option<i64>,
    pub failed_secs: Option<i64>,
    pub resolution_secs: i64,
}

impl Default for HistoryRetention {
    fn default() -> Self {
        Self {
            completed_secs: Some(30 * 86400),
            failed_secs: Some(90 * 86400),
            resolution_secs: 90 * 86400,
        }
    }
}

impl HistoryRetention {
    pub fn parse(value: Option<&Value>) -> Result<Self> {
        let Some(value) = value else {
            return Ok(Self::default());
        };
        let Value::Map(opts) = value else {
            return Err(IntentError::type_error("retention must be a map"));
        };
        let mut policy = Self::default();
        let mut enabled = true;
        for (key, value) in opts {
            match (key.as_str(), value) {
                ("enabled", Value::Bool(b)) => enabled = *b,
                ("resolution_days", Value::Int(n)) if (1..=365000).contains(n) => {
                    policy.resolution_secs = n * 86400;
                }
                ("completed_days" | "failed_days", Value::Int(n)) if (1..=365000).contains(n) => {
                    let ttl = Some(n * 86400);
                    if key == "completed_days" {
                        policy.completed_secs = ttl;
                    } else {
                        policy.failed_secs = ttl;
                    }
                }
                _ => return Err(IntentError::runtime_error(
                    "retention accepts only enabled (boolean), completed_days, failed_days and resolution_days (integers 1..365000)"
                )),
            }
        }
        if !enabled {
            policy.completed_secs = None;
            policy.failed_secs = None;
        }
        Ok(policy)
    }

    fn ttl(&self, data: &HashMap<String, Value>) -> Option<i64> {
        match data.get("status") {
            Some(Value::String(s)) => match s.as_str() {
                "completed" | "cancelled" => self.completed_secs,
                "dead" | "failed" | "expired" | "resolved_non_success" => self.failed_secs,
                _ => None,
            },
            _ => None,
        }
    }
}

/// One SET saves both state and expiration. Returning to a live state removes
/// the TTL in the same write, so expiration cannot delete a newly retried job.
#[cfg(test)]
pub(super) fn save(handle: &Value, key: &str, data: HashMap<String, Value>) -> Result<()> {
    let ttl = JOB_RUNTIME
        .history_retention
        .read()
        .map_err(|_| IntentError::runtime_error("job history configuration lock poisoned"))?
        .ttl(&data);
    kv::kv_set(handle, key, &Value::Map(data), ttl)
}

pub(super) struct Prepared {
    pub next: kv::conditional::Snapshot,
    expected: Option<kv::conditional::Snapshot>,
    key: String,
    owner: String,
    ttl: Option<i64>,
    remove: Vec<String>,
    pending: Option<String>,
}
impl Prepared {
    pub fn new(
        handle: &Value,
        key: &str,
        expected: Option<kv::conditional::Snapshot>,
        mut data: HashMap<String, Value>,
    ) -> Result<Self> {
        let field = |name: &str| match data.get(name) {
            Some(Value::String(s)) => s.clone(),
            _ => String::new(),
        };
        let owner = field("id");
        // Legacy options could replace the stored owner without changing
        // the primary key. Never use such a record to release another job.
        if owner.is_empty() || key.strip_prefix("jobs:data:") != Some(&owner) {
            let stored = Uuid::parse_str(&owner)
                .map_or_else(|_| "missing or invalid".to_string(), |id| id.to_string());
            return Err(IntentError::runtime_error(format!(
                "inconsistent stored job identity for {key}: owner {stored}"
            )));
        }
        let status = field("status");
        let mut pending = if matches!(status.as_str(), "pending" | "scheduled" | "retrying") {
            Some(field("pending_key"))
                .filter(|k| k.starts_with("jobs:pending:") && k.ends_with(&format!(":{owner}")))
        } else {
            None
        };
        let mut remove = Vec::new();
        if let Some(Value::Map(old)) = expected.as_ref().map(|s| s.value()) {
            if let Some(Value::String(k)) = old.get("pending_key") {
                if status != "outcome_unknown"
                    && k.starts_with("jobs:pending:")
                    && k.ends_with(&format!(":{owner}"))
                {
                    remove.push(k.clone());
                }
            }
        }
        if !matches!(status.as_str(), "active" | "outcome_unknown") {
            remove.push(format!("jobs:active:{owner}"));
        }
        if matches!(status.as_str(), "cancelled" | "dead" | "failed" | "expired") {
            let key = field("dedup_key");
            if key.starts_with("jobs:unique:") {
                remove.push(key);
            }
        }
        // Only an explicit schedule can delay a claim. Put it in a separate
        // subrange of the existing index, including on legacy deferral. A
        // manual retry after backoff keeps its new, immediate ordering key.
        if let (Some(k), Some(Value::String(when))) = (&mut pending, data.get("scheduled_at")) {
            if let Some((prefix, timestamp)) = k
                .strip_suffix(&format!(":{owner}"))
                .and_then(|s| s.rsplit_once(':'))
            {
                if !timestamp.starts_with('s')
                    && when.len() >= 20
                    && when.bytes().all(|b| b.is_ascii_digit())
                    && (timestamp <= when.as_str() || when > &super::timestamp_key())
                {
                    *k = format!("{prefix}:s{when}:{owner}");
                    data.insert("pending_key".into(), Value::String(k.clone()));
                }
            }
        }
        if matches!(
            status.as_str(),
            "pending" | "scheduled" | "retrying" | "failed"
        ) {
            for key in [
                "claim_token",
                "worker_id",
                "execution_phase",
                "lease_expires_at_ms",
                "_lease_ready_status",
            ] {
                data.remove(key);
            }
        }
        let ttl = JOB_RUNTIME
            .history_retention
            .read()
            .map_err(|_| IntentError::runtime_error("job history configuration lock poisoned"))?
            .ttl(&data);
        // One ID per prepared mutation, stable across acknowledgement loss.
        data.insert(
            "_job_write_id".into(),
            Value::String(Uuid::new_v4().to_string()),
        );
        let next = kv::conditional::Snapshot::prepare(handle, &Value::Map(data))?;
        Ok(Self {
            next,
            expected,
            key: key.into(),
            owner,
            ttl,
            remove,
            pending,
        })
    }
    fn admission_key(&self, id: &str) -> Result<&str> {
        self.pending
            .as_deref()
            .filter(|_| self.owner == id && self.expected.is_none())
            .ok_or_else(|| {
                IntentError::runtime_error(format!(
                    "inconsistent job identity or missing ready key for {}",
                    self.key
                ))
            })
    }
    pub fn admit(
        &self,
        handle: &Value,
        id: &str,
        unique: Option<(&str, i64)>,
    ) -> Result<Option<String>> {
        kv::job_leases::admit(handle, id, self.admission_key(id)?, &self.next, unique)
            .map_err(|e| IntentError::runtime_error(format!("enqueue candidate {id}: {e}")))
    }
    pub fn apply(&self, handle: &Value) -> Result<bool> {
        kv::conditional::write(
            handle,
            &self.key,
            self.expected.as_ref(),
            &self.next,
            self.ttl,
            &self.owner,
            &self.remove,
            self.pending.as_deref(),
            false,
        )
    }
    pub fn apply_owned(&self, handle: &Value) -> Result<bool> {
        kv::conditional::write(
            handle,
            &self.key,
            self.expected.as_ref(),
            &self.next,
            self.ttl,
            &self.owner,
            &self.remove,
            self.pending.as_deref(),
            true,
        )
    }
    pub fn retry(&self, handle: &Value) -> Result<bool> {
        self.retry_write(handle, Write::Persist)
    }

    // Retry a prepared write, never perform or on_failure. A definitive
    // denial may strand an unstarted job for recovery, but must not strand
    // its worker. After entry, keep trying to preserve the actual result.
    fn retry_write(&self, handle: &Value, kind: Write) -> Result<bool> {
        let id = &self.owner;
        let mut warned = false;
        loop {
            let error = match self.apply_owned(handle) {
                Ok(applied) => return Ok(applied),
                Err(error) => error,
            };
            #[cfg(test)]
            super::persistence_tests::rejected(&self.next);
            if kv::conditional::is_permission_error(&error)
                && (matches!(kind, Write::RestoreUnstarted)
                    || matches!(self.expected.as_ref().map(kv::conditional::Snapshot::value),
                    Some(Value::Map(ref old)) if kv::job_leases::batch::current(old)
                        && matches!(old.get("status"), Some(Value::String(s)) if s == "claimed")))
            {
                return Err(error);
            }
            if !warned {
                eprintln!("[ntnt] job '{id}': storage unavailable; retrying persistence only");
                warned = true;
            }
            if sleep_cancellable(std::time::Duration::from_millis(100)) {
                eprintln!("[ntnt] job '{id}': persistence interrupted; reconcile durable state before replaying work");
                return Err(error);
            }
        }
    }
}

pub(super) enum Write {
    Persist,
    RestoreUnstarted,
}

pub(super) fn worker_write(
    handle: &Value,
    key: &str,
    expected: &mut Option<kv::conditional::Snapshot>,
    data: &HashMap<String, Value>,
    kind: Write,
) -> bool {
    let result: Result<bool> = (|| {
        let prepared = Prepared::new(handle, key, expected.clone(), data.clone())?;
        if prepared.retry_write(handle, kind)? {
            *expected = Some(prepared.next);
            Ok(true)
        } else {
            Ok(false)
        }
    })();
    match result {
        Ok(applied) => applied,
        Err(error) => {
            eprintln!("[ntnt] {key}: job state was not persisted: {error}");
            false
        }
    }
}

#[test]
fn denied_unstarted_restore_releases_worker_but_result_persistence_retries() {
    use crate::stdlib::redis_test_server as peer;
    // Deny the first read, then report a missing primary. An extra try
    // changes the result to Ok(false); no elapsed-time assertion is needed.
    let run = |kind| {
        let server = peer::start(vec![peer::Plan::DenyFirstRead], None);
        let store = kv::open_job_reader(&format!("redis://127.0.0.1:{}", server.port)).unwrap();
        let h = store.value();
        let mut job = HashMap::from([
            ("id".into(), Value::String("x".into())),
            ("status".into(), Value::String("active".into())),
            (
                "pending_key".into(),
                Value::String("jobs:pending:50:0:x".into()),
            ),
        ]);
        let before = kv::conditional::Snapshot::prepare(h, &Value::Map(job.clone())).unwrap();
        job.insert("status".into(), Value::String("retrying".into()));
        let prepared = Prepared::new(h, "jobs:data:x", Some(before), job).unwrap();
        prepared.retry_write(h, kind)
    };
    assert!(kv::conditional::is_permission_error(
        &run(Write::RestoreUnstarted).unwrap_err()
    ));
    assert!(!run(Write::Persist).unwrap());
}
