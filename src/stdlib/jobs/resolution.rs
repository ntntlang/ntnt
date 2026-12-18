//! Explicit operator decisions. An actor is an audit label supplied by the
//! trusted caller, never authentication. Applications authorize separately.
use super::*;
use kv::job_leases::resolution as store;
use serde_json::Value as Json;

type Reply = std::result::Result<Json, String>;
type DecisionResult = std::result::Result<Json, &'static str>;
const INVALID: &str = "expected observation_id, outcome, actor, reason and optional evidence_ref";
const UNAVAILABLE: &str = "resolution store unavailable";

fn label(value: &str, max: usize) -> bool {
    !value.trim().is_empty() && value.len() <= max && !value.chars().any(char::is_control)
}
fn check_id(id: &str) -> std::result::Result<(), &'static str> {
    if !store::valid_id(id) {
        return Err("invalid job ID");
    }
    if JOB_RUNTIME
        .test_queue
        .lock()
        .map_err(|_| UNAVAILABLE)?
        .is_some()
    {
        return Err("job resolution is unavailable in testing mode");
    }
    Ok(())
}
fn receipt(value: store::Receipt) -> DecisionResult {
    serde_json::to_value(value).map_err(|_| "cannot encode resolution receipt")
}

// Only echo ordinary queue IDs. Never include user-supplied labels, store
// URLs, raw errors, or an arbitrary string passed in place of a job ID.
fn contextualize(id: &str, result: DecisionResult) -> Reply {
    result.map_err(|message| {
        if store::valid_id(id)
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            format!("job '{id}': {message}")
        } else {
            message.to_owned()
        }
    })
}

/// Confirm the external outcome of the inspected attempt. This neither
/// schedules a retry nor invokes a job or failure handler.
pub fn resolve_job(id: &str, options: Json) -> Reply {
    contextualize(id, decide_once(id, options))
}

fn decide_once(id: &str, options: Json) -> DecisionResult {
    check_id(id)?;
    if reconciliation::in_cli() {
        return Err("cannot resolve during read-only inspection");
    }
    let decision: store::Decision = serde_json::from_value(options).map_err(|_| INVALID)?;
    if decision.observation_id.len() != 64
        || !decision
            .observation_id
            .bytes()
            .all(|b| b.is_ascii_hexdigit())
    {
        return Err("pass the observation_id from job_reconciliation");
    }
    if !label(&decision.actor, 128)
        || !label(&decision.reason, 1024)
        || decision
            .evidence_ref
            .as_deref()
            .is_some_and(|s| !label(s, 512))
    {
        return Err("use nonblank single-line actor, reason and optional evidence_ref (maximum 128, 1024 and 512 bytes)");
    }
    if !matches!(decision.outcome.as_str(), "success" | "non_success") {
        return Err("outcome must be success or non_success");
    }
    // configure_queue holds this lock until both the store and policy are
    // installed. Do not mix one queue's decision with another queue's TTLs.
    let (handle, policy) = {
        let mut info = JOB_RUNTIME.kv_handle_info.lock().map_err(|_| UNAVAILABLE)?;
        let handle = JOB_RUNTIME
            .init_locked(&mut info)
            .map_err(|_| UNAVAILABLE)?;
        let policy = *JOB_RUNTIME
            .history_retention
            .read()
            .map_err(|_| UNAVAILABLE)?;
        (handle, policy)
    };
    let history_ttl = if decision.outcome == "success" {
        policy.completed_secs
    } else {
        policy.failed_secs
    };
    receipt(store::resolve(
        &handle,
        id,
        &decision,
        history_ttl,
        policy.resolution_secs,
    )?)
}

/// Read the independent, finite receipt, even after terminal job cleanup.
pub fn job_resolution(id: &str) -> Reply {
    contextualize(
        id,
        check_id(id).and_then(|_| {
            reconciliation::with_reader(|handle| receipt(store::lookup(handle, id)?))
        }),
    )
}

fn native_result(result: Reply) -> Result<Value> {
    Ok(match result {
        Ok(page) => Value::ok(crate::stdlib::json::json_to_intent_value(&page)),
        Err(message) => Value::err(Value::String(message)),
    })
}

pub(super) fn decide(args: &[Value]) -> Result<Value> {
    let [Value::String(id), Value::Map(options)] = args else {
        return native_result(Err(INVALID.into()));
    };
    // Reject nonstrings, including Secret, before any lossy conversion.
    if !options.values().all(|v| matches!(v, Value::String(_))) {
        return native_result(Err(INVALID.into()));
    }
    native_result(resolve_job(id, kv::value_to_json_public(&args[1])))
}

pub(super) fn lookup(args: &[Value]) -> Result<Value> {
    match args {
        [Value::String(id)] => native_result(job_resolution(id)),
        _ => native_result(Err("job_resolution requires a job ID".into())),
    }
}
