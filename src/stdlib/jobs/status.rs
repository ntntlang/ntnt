//! `ntnt jobs status`: counts by status, due work and the lease recovery
//! backlog. Reads only; recovery and every repair stay with the workers.
use super::*;
pub use kv::job_leases::status::RecoveryBacklog;
use kv::job_leases::status::{job_ids, recovery_backlog, store_now_ns, STATUS_LEASE_LIMIT};
use serde_json::{json, Value as Json};

/// Queued work that is due at the status sample.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DueWork {
    /// Queued jobs whose eligibility time is at or before the sample.
    pub due_now: u64,
    /// How long the longest-waiting due job has been eligible, in
    /// nanoseconds. Measured from eligibility, never from creation.
    pub oldest_wait_ns: Option<u128>,
    /// Job records that could not be read, and queued records without a
    /// usable eligibility time. When nonzero, the other fields are lower
    /// bounds.
    pub unclassified: u64,
}

impl DueWork {
    /// Whether every job record was read and classified.
    pub fn complete(&self) -> bool {
        self.unclassified == 0
    }
}

/// One `ntnt jobs status` reading. Every time-dependent field uses the same
/// store-clock sample.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobStatusSnapshot {
    pub counts: JobStatusCounts,
    /// The store-clock sample, in nanoseconds since the Unix epoch.
    pub sampled_at_ns: u128,
    pub due: DueWork,
    /// Expired claims awaiting recovery, or why they could not be read.
    pub recovery: std::result::Result<RecoveryBacklog, String>,
}

/// Read counts, due work and the recovery backlog of the configured store.
///
/// The clock is sampled once, from the source recovery uses: Redis or Valkey
/// server time, or this host's clock for SQLite. The job records are read in
/// the existing single pass; the lease index is read once, bounded.
pub fn job_status_snapshot() -> Result<JobStatusSnapshot> {
    let handle = JOB_RUNTIME.get_or_init_kv()?;
    sample(&handle)
}

fn sample(handle: &Value) -> Result<JobStatusSnapshot> {
    snapshot(handle, store_now_ns(handle)?, STATUS_LEASE_LIMIT)
}

pub(super) fn snapshot(
    handle: &Value,
    now_ns: u128,
    lease_limit: usize,
) -> Result<JobStatusSnapshot> {
    // Lease deadlines are whole milliseconds on the same clock.
    let now_ms = i64::try_from(now_ns / 1_000_000).unwrap_or(i64::MAX);
    let recovery = recovery_backlog(handle, now_ms, lease_limit).map_err(|error| error.to_string());
    let mut counts = JobStatusCounts::default();
    let mut due = DueWork::default();
    let mut earliest: Option<u128> = None;
    for id in job_ids(handle)? {
        // Read the pair atomically without a writer lock. A job cleared or
        // expired since enumeration no longer contributes to the observed total.
        let pair = kv::job_leases::reconciliation::status_pair(handle, &id)?;
        let primary = match pair.primary {
            Ok(None) => continue,
            Ok(Some(raw)) => raw.value(),
            Err(()) => Value::Unit,
        };
        counts.total += 1;
        let Value::Map(data) = primary else {
            counts.unreadable += 1;
            due.unclassified += 1;
            continue;
        };
        let status = pair.lease.ok().and_then(|lease| {
            match reconciliation::uncertainty(&id, &data, lease.as_ref()).ok()? {
                Some(_) => Some("outcome_unknown"),
                None => match data.get("status") {
                    Some(Value::String(s)) => Some(s.as_str()),
                    _ => None,
                },
            }
        });
        match status {
            Some("pending") => counts.pending += 1,
            Some("scheduled") => counts.scheduled += 1,
            Some("active") => counts.active += 1,
            Some("claimed") => counts.claimed += 1,
            Some("outcome_unknown") => counts.outcome_unknown += 1,
            Some("resolved_non_success") => counts.resolved_non_success += 1,
            Some("completed") => counts.completed += 1,
            Some("retrying") => counts.retrying += 1,
            Some("dead") => counts.dead += 1,
            Some("cancelled") => counts.cancelled += 1,
            Some("expired") => counts.expired += 1,
            Some("failed") => counts.failed += 1,
            _ => {
                counts.unreadable += 1;
                due.unclassified += 1;
                continue;
            }
        }
        match eligibility(&data, now_ns) {
            Eligibility::NotQueued => {}
            Eligibility::Unknown => due.unclassified += 1,
            Eligibility::At(at) if at <= now_ns => {
                due.due_now += 1;
                earliest = Some(earliest.map_or(at, |earliest| earliest.min(at)));
            }
            // Not due yet, including a time ahead of this host's clock.
            Eligibility::At(_) => {}
        }
    }
    due.oldest_wait_ns = earliest.map(|at| now_ns - at);
    Ok(JobStatusSnapshot {
        counts,
        sampled_at_ns: now_ns,
        due,
        recovery,
    })
}

/// Same versioned report for the native module and the JSON command.
/// A failed enumeration or clock read is an error, not an empty report.
pub fn jobs_status() -> std::result::Result<Json, &'static str> {
    const UNAVAILABLE: &str = "job status store unavailable";
    if JOB_RUNTIME
        .test_queue
        .lock()
        .map_err(|_| UNAVAILABLE)?
        .is_some()
    {
        return Err("jobs_status requires a persistent queue, not testing mode");
    }
    reconciliation::with_reader(|handle| sample(handle).map_err(|_| UNAVAILABLE)?.report())
}

pub(super) fn native(args: &[Value]) -> Result<Value> {
    // Zero arity is also used by variadic natives. Do not silently turn
    // a requested filter into a report for the whole store in warn mode.
    if !args.is_empty() {
        return Ok(Value::err(Value::String(
            "jobs_status takes no arguments".into(),
        )));
    }
    Ok(match jobs_status() {
        Ok(report) => Value::ok(crate::stdlib::json::json_to_intent_value(&report)),
        Err(message) => Value::err(Value::String(message.into())),
    })
}

// Quality is per metric: a gap can leave a known lower bound for one
// category and no evidence at all for a second category.
fn measure(value: Option<u64>, complete: bool) -> Json {
    if complete {
        json!({"value":value,"quality":"exact"})
    } else if let Some(n) = value {
        json!({"value":n,"quality":"lower_bound"})
    } else {
        json!({"value":null,"quality":"unknown"})
    }
}
fn metric(n: u64, complete: bool) -> Json {
    measure((complete || n != 0).then_some(n), complete)
}

impl JobStatusSnapshot {
    pub(super) fn report(&self) -> std::result::Result<Json, &'static str> {
        // The native JSON bridge uses signed 64-bit integers. Never round a
        // nanosecond epoch through a float or present an overflow as zero.
        let ms = |ns: u128| {
            i64::try_from(ns / 1_000_000)
                .map(|n| n as u64)
                .map_err(|_| "job status time out of range")
        };
        let sample = ms(self.sampled_at_ns)?;
        let c = &self.counts;
        let count = |n| metric(n, c.unreadable == 0);
        let due = &self.due;
        let backlog = self.recovery.as_ref().ok();
        let recovery = |f: fn(&RecoveryBacklog) -> u64| match backlog {
            Some(r) => metric(f(r), r.complete()),
            None => json!({"value":null,"quality":"unavailable"}),
        };
        Ok(json!({
            "schema_version": 1,
            "scope": "shared_queue",
            "sampled_at_ms": sample,
            "complete": due.complete() && c.unreadable == 0 && backlog.is_some_and(RecoveryBacklog::complete),
            "counts": {
                "total": c.total,
                "unreadable": c.unreadable,
                "pending": count(c.pending),
                "scheduled": count(c.scheduled),
                "claimed": count(c.claimed),
                "active": count(c.active),
                "outcome_unknown": count(c.outcome_unknown),
                "completed": count(c.completed),
                "retrying": count(c.retrying),
                "failed": count(c.failed),
                "dead": count(c.dead),
                "cancelled": count(c.cancelled),
                "expired": count(c.expired),
                "resolved_non_success": count(c.resolved_non_success),
            },
            "due": {
                "now": metric(due.due_now, due.complete()),
                "oldest_wait_ms": measure(due.oldest_wait_ns.map(ms).transpose()?, due.complete()),
                "unclassified": due.unclassified,
            },
            "recovery": {
                "expired": recovery(|r| r.unstarted + r.executing),
                "unstarted": recovery(|r| r.unstarted),
                "executing": recovery(|r| r.executing),
                "unreadable": backlog.map(|r| r.unreadable),
                "truncated": backlog.map(|r| r.truncated),
            },
        }))
    }
}

enum Eligibility {
    NotQueued,
    /// Queued, but without a usable time.
    Unknown,
    At(u128),
}

/// Only an explicit schedule gates work. A writer ahead of the sample
/// contributes zero wait, not a reason to omit an immediately runnable job.
fn eligibility(data: &HashMap<String, Value>, now_ns: u128) -> Eligibility {
    match data.get("status") {
        Some(Value::String(status))
            if matches!(
                status.as_str(),
                "pending" | "scheduled" | "retrying" | "failed"
            ) => {}
        _ => return Eligibility::NotQueued,
    }
    // Numeric ordering keys include old schedules. New schedules carry an
    // explicit `s` prefix; scheduled_at is still checked by the worker.
    let ready = match data.get("pending_key") {
        Some(Value::String(key)) => key.strip_prefix("jobs:pending:").and_then(|rest| {
            let mut parts = rest.splitn(3, ':');
            let (_priority, time, _id) = (parts.next()?, parts.next()?, parts.next()?);
            let scheduled = time.strip_prefix('s');
            nanos(scheduled.unwrap_or(time)).map(|at| (at, scheduled.is_some()))
        }),
        _ => None,
    };
    let Some((ordered, scheduled)) = ready else {
        return Eligibility::Unknown;
    };
    let ready = if scheduled {
        ordered
    } else {
        ordered.min(now_ns)
    };
    match data.get("scheduled_at") {
        None => Eligibility::At(ready),
        Some(Value::String(at)) => match nanos(at) {
            Some(at) => Eligibility::At(ready.max(at)),
            None => Eligibility::Unknown,
        },
        Some(_) => Eligibility::Unknown,
    }
}

/// A decimal nanosecond timestamp, zero-padded as `timestamp_key` writes it.
fn nanos(text: &str) -> Option<u128> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

impl JobStatusSnapshot {
    /// The due-work lines of `ntnt jobs status`, without indentation. A count
    /// from an incomplete read is shown as a lower bound, or as unknown when
    /// nothing was found.
    pub fn due_work_lines(&self) -> Vec<String> {
        let due = &self.due;
        let mut gaps = Vec::new();
        if !due.complete() {
            gaps.push(format!(
                "{} could not be classified",
                count(due.unclassified, "job record", "job records")
            ));
        }
        let due_now = bounded(due.due_now.to_string(), due.due_now, Vec::new(), gaps);
        let oldest = match due.oldest_wait_ns {
            Some(wait) if due.complete() => format!("{} since eligible", duration(wait)),
            Some(wait) => format!("at least {} since eligible", duration(wait)),
            None if due.complete() => "none".to_owned(),
            None => "unknown".to_owned(),
        };
        let recovery = match &self.recovery {
            Ok(backlog) => {
                let expired = backlog.unstarted + backlog.executing;
                let mut details = Vec::new();
                if expired > 0 {
                    details.push(format!(
                        "{} unstarted, {} will need reconciliation",
                        backlog.unstarted, backlog.executing
                    ));
                }
                let mut gaps = Vec::new();
                if backlog.unreadable > 0 {
                    gaps.push(format!(
                        "{} unreadable",
                        count(backlog.unreadable, "lease entry", "lease entries")
                    ));
                }
                if backlog.truncated {
                    gaps.push("more due entries not inspected".to_owned());
                }
                let claims = format!(
                    "{} awaiting recovery",
                    count(expired, "expired claim", "expired claims")
                );
                bounded(claims, expired, details, gaps)
            }
            Err(error) => format!("unavailable ({error})"),
        };
        vec![
            format!("Due now:    {due_now}"),
            format!("Oldest due: {oldest}"),
            format!("Recovery:   {recovery}"),
        ]
    }
}

/// "value (details)". When `gaps` names what could not be read, the value is
/// a lower bound, "at least value (details; gaps)", or "unknown (gaps)" if
/// nothing was found.
fn bounded(value: String, found: u64, mut details: Vec<String>, gaps: Vec<String>) -> String {
    let prefix = match (gaps.is_empty(), found) {
        (true, _) => "",
        (false, 0) => return format!("unknown ({})", gaps.join("; ")),
        (false, _) => "at least ",
    };
    details.extend(gaps);
    if details.is_empty() {
        format!("{prefix}{value}")
    } else {
        format!("{prefix}{value} ({})", details.join("; "))
    }
}

fn count(n: u64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// The two largest units of a wait, rounded down so that it is also a valid
/// lower bound: "250ms", "2m 5s", "3d 4h".
fn duration(nanos: u128) -> String {
    let mut rest = nanos / 1_000_000_000;
    if rest == 0 {
        return format!("{}ms", nanos / 1_000_000);
    }
    let mut parts = Vec::new();
    for (size, unit) in [(86_400, "d"), (3_600, "h"), (60, "m"), (1, "s")] {
        let n = rest / size;
        rest %= size;
        if n > 0 || !parts.is_empty() {
            parts.push(format!("{n}{unit}"));
        }
        if parts.len() == 2 {
            break;
        }
    }
    parts.join(" ")
}
