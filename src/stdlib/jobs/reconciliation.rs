//! One allowlisted view for NTNT and the CLI. This is not a resolution
//! receipt or authority to rerun a job.
use super::*;
use kv::job_leases::{reconciliation as store, status::store_now_ns, Lease};
use serde_json::{json, Value as Json};

type QueryResult<T> = std::result::Result<T, &'static str>;
const UNAVAILABLE: &str = "reconciliation store unavailable";
const UNREADABLE: &str = "unreadable reconciliation record";

// The CLI evaluates configure_queue before inspecting. Give that synchronous
// replay a private reader instead of publishing it as the worker's store.
#[derive(Default)]
struct CliReader {
    selected: Option<QueueStore>,
    reader: Option<kv::OwnedKvHandle>,
    invalid: bool,
}

tokio::task_local! {
    static CLI_READER: RefCell<CliReader>;
    static SELECTION_PENDING: std::cell::Cell<bool>;
}

/// Loading a worker or operator entry point must not turn a caught selection
/// error into authority to run on the default (or a previous) queue.
#[doc(hidden)]
pub fn eval_queue_setup(run: impl FnOnce() -> Result<Value>) -> Result<()> {
    SELECTION_PENDING.sync_scope(std::cell::Cell::new(false), || {
        let result = run()?;
        if matches!(result, Value::EnumValue { enum_name, variant, .. }
            if enum_name == "Result" && variant == "Err")
        {
            return Err(IntentError::runtime_error(
                "job queue configuration returned an error",
            ));
        }
        require_selection()
    })
}

pub(super) fn require_selection() -> Result<()> {
    if SELECTION_PENDING
        .try_with(std::cell::Cell::get)
        .unwrap_or(false)
    {
        return Err(IntentError::runtime_error(
            "job queue configuration failed; select a compatible job store before continuing",
        ));
    }
    Ok(())
}

pub(super) fn configured() -> Result<Value> {
    let _ = SELECTION_PENDING.try_with(|pending| pending.set(false));
    Ok(Value::ok(Value::Unit))
}

/// Scope configuration replay and inspection together. The previous runtime
/// configuration is not replaced, including when loading the file fails.
#[doc(hidden)]
pub fn with_reconciliation_config<T>(run: impl FnOnce() -> T) -> T {
    CLI_READER.sync_scope(RefCell::default(), run)
}

pub(super) fn in_cli() -> bool {
    CLI_READER.try_with(|_| ()).is_ok()
}

// The first worker/CLI pass needs a persistent selection. A private replay
// of an already admitted testing host handles capture separately.
pub(super) fn needs_persistent_store() -> bool {
    in_cli() || SELECTION_PENDING.try_with(|_| ()).is_ok()
}

// An explicitly requested store must open successfully, even if source
// code catches a validation or open error and returns a non-error value.
pub(crate) fn invalidate_queue_selection() {
    let _ = SELECTION_PENDING.try_with(|pending| pending.set(true));
    // Revoke access, not ownership. A repeated selection of the same
    // endpoint must not require a second handshake to the same store.
    let _ = CLI_READER.try_with(|slot| slot.borrow_mut().invalid = true);
}

fn open_reader(endpoint: &QueueStore) -> Result<kv::OwnedKvHandle> {
    let reader = kv::open_queue_reader(&endpoint.url, endpoint.timeouts)?;
    kv::job_leases::format::inspect(reader.value())?;
    Ok(reader)
}

pub(super) fn cli_reader(configure: Option<&QueueStore>) -> Option<Result<Value>> {
    CLI_READER
        .try_with(|slot| {
            let mut slot = slot.borrow_mut();
            if let Some(endpoint) = configure {
                slot.invalid = true;
                if let Some(previous) = &slot.selected {
                    if !previous.matches(endpoint)? {
                        // Release the old connection before opening a different
                        // endpoint, including for client-limited servers.
                        slot.reader = None;
                    }
                }
            } else if slot.invalid {
                return Err(IntentError::runtime_error("job queue configuration failed"));
            }
            let handle = if let Some(reader) = &slot.reader {
                if configure.is_some() {
                    // Matching policy permits reuse, but not a successful
                    // selection while the reader is offline or incompatible.
                    kv::job_leases::format::inspect(reader.value())?;
                }
                reader.value().clone()
            } else {
                let endpoint = configure.cloned().unwrap_or_default();
                let reader = open_reader(&endpoint)?;
                let handle = reader.value().clone();
                slot.reader = Some(reader);
                slot.selected = Some(endpoint);
                handle
            };
            slot.invalid = false;
            Ok(handle)
        })
        .ok()
}

pub(super) fn native(args: &[Value]) -> Result<Value> {
    let result = match args {
        [] => job_reconciliation(None, None, None),
        [Value::Map(opts)]
            if opts.iter().all(|(k, v)| {
                matches!(k.as_str(), "job_id" | "queue" | "cursor") && matches!(v, Value::String(_))
            }) =>
        {
            let field = |name: &str| match opts.get(name) {
                Some(Value::String(s)) => Some(s.as_str()),
                _ => None,
            };
            job_reconciliation(field("job_id"), field("queue"), field("cursor"))
        }
        _ => Err("job_reconciliation expects a map of string options: job_id, queue, cursor"),
    };
    Ok(match result {
        Ok(page) => Value::ok(crate::stdlib::json::json_to_intent_value(&page)),
        Err(message) => Value::err(Value::String(message.into())),
    })
}

/// Inspect unresolved attempts only. A page is a walk over consistent
/// record pairs, not a point-in-time snapshot of the whole queue.
pub fn job_reconciliation(
    job_id: Option<&str>,
    queue: Option<&str>,
    cursor: Option<&str>,
) -> QueryResult<Json> {
    if job_id.is_some() && cursor.is_some() {
        return Err("job_id and cursor cannot be combined");
    }
    if job_id.is_some_and(|s| s.is_empty() || s.ends_with(":__type")) || queue == Some("") {
        return Err("invalid reconciliation job_id or queue");
    }
    if bootstrap::test_queue()
        .lock()
        .map_err(|_| UNAVAILABLE)?
        .is_some()
    {
        return Err("reconciliation is unavailable in testing mode");
    }
    with_reader(|handle| inspect(handle, job_id, queue, cursor))
}

fn reader_error(e: IntentError) -> &'static str {
    // Public monitoring gets only a known diagnostic, never raw backend errors.
    match e {
        IntentError::RuntimeError { message, .. }
            if message == kv::job_leases::format::INCOMPATIBLE =>
        {
            kv::job_leases::format::INCOMPATIBLE
        }
        _ => UNAVAILABLE,
    }
}

pub(super) fn with_reader<T>(read: impl FnOnce(&Value) -> QueryResult<T>) -> QueryResult<T> {
    require_selection().map_err(reader_error)?;
    // Application code may already have an open store (including an
    // in-memory queue). Do not initialize a writable default on a cold read.
    let cold;
    let handle = if let Some(handle) = bootstrap::handle() {
        handle
    } else if let Some(reader) = cli_reader(None) {
        reader.map_err(reader_error)?
    } else {
        let configured = JOB_RUNTIME
            .kv_handle_info
            .lock()
            .map_err(|_| UNAVAILABLE)?
            .clone();
        match configured {
            Some(h) => h.to_value(),
            None => {
                cold = open_reader(&QueueStore::default()).map_err(reader_error)?;
                cold.value().clone()
            }
        }
    };
    read(&handle)
}

fn inspect(
    handle: &Value,
    job_id: Option<&str>,
    queue: Option<&str>,
    cursor: Option<&str>,
) -> QueryResult<Json> {
    let sampled_at_ms = i64::try_from(store_now_ns(handle).map_err(|_| UNAVAILABLE)? / 1_000_000)
        .map_err(|_| UNAVAILABLE)?;
    let page = match job_id {
        Some(id) => store::Page {
            ids: vec![id.to_owned()],
            next: None,
        },
        None => store::page(handle, cursor).map_err(|e| match e {
            store::ReadError::InvalidCursor => "invalid reconciliation cursor",
            _ => UNAVAILABLE,
        })?,
    };
    let mut items = Vec::new();
    let mut unreadable = 0;
    for id in page.ids {
        let pair = store::pair(handle, &id).map_err(|_| UNAVAILABLE)?;
        match project(handle, &id, pair, queue, sampled_at_ms) {
            Err(UNAVAILABLE) => return Err(UNAVAILABLE),
            Ok(Some(row)) => items.push(row),
            Ok(None) if job_id.is_some() => return Err("no matching unresolved job"),
            Ok(None) => (),
            Err(e) if job_id.is_some() => return Err(e),
            Err(_) => unreadable += 1,
        }
    }
    Ok(json!({
        "schema_version": 1,
        "sampled_at_ms": sampled_at_ms,
        "items": items,
        "unreadable": unreadable,
        "next_cursor": page.next,
    }))
}

fn millis(ns: Option<&str>) -> Option<i64> {
    let ns = ns?.parse::<u128>().ok()?;
    i64::try_from(ns / 1_000_000).ok()
}

// Inspection and shared queue counts must agree about a missing lease,
// a legacy force-cancel, or a record whose lease belongs to another attempt.
pub(super) struct Uncertainty {
    source: &'static str,
    reason: &'static str,
    since: Option<i64>,
}

pub(super) fn uncertainty(
    id: &str,
    data: &HashMap<String, Value>,
    lease: Option<&kv::conditional::Snapshot>,
) -> QueryResult<Option<Uncertainty>> {
    let text = |name: &str| match data.get(name) {
        Some(Value::String(s)) if !s.is_empty() => Some(s.as_str()),
        _ => None,
    };
    let number = |name: &str| match data.get(name) {
        Some(Value::Int(n)) if *n >= 0 => Some(*n),
        _ => None,
    };
    if text("id") != Some(id) {
        return Err(UNREADABLE);
    }
    let status = text("status").ok_or(UNREADABLE)?;
    let token = text("claim_token");
    let (source, reason, since) = match status {
        "outcome_unknown" if lease.is_none() => {
            // Never copy arbitrary recovery text or guess the time from
            // creation/lease expiry. Forced stops use the operator clock.
            let (reason, at) = match text("recovery_reason") {
                Some("execution_lease_expired") => {
                    ("execution_lease_expired", number("recovered_at_ms"))
                }
                Some("operator_force_stop") => {
                    ("operator_force_stop", millis(text("force_stopped_at")))
                }
                value => match value.and_then(super::outcome::known_reason) {
                    Some(known) => (known, number("recovered_at_ms")),
                    None => ("unknown", None),
                },
            };
            ("stored", reason, at)
        }
        "claimed" | "active" => {
            if let Some(raw) = lease {
                let lease: Lease = serde_json::from_value(kv::value_to_json_public(&raw.value()))
                    .map_err(|_| UNREADABLE)?;
                if token != Some(lease.token.as_str())
                    || text("worker_id") != Some(lease.owner.as_str())
                    || !matches!(
                        (status, lease.phase.as_str()),
                        ("active", "executing") | ("claimed", "claimed")
                    )
                {
                    return Err(UNREADABLE);
                }
                // Even an expired lease is not a committed recovery decision.
                return Ok(None);
            }
            (
                "projected",
                if token.is_some() {
                    "missing_lease"
                } else {
                    "legacy_active_without_lease"
                },
                None,
            )
        }
        // The old force-cancel writer changed status but kept evidence
        // of a possible effect. Match the history-clear protection.
        "cancelled" if lease.is_none() => match data.get("execution_phase") {
            Some(Value::String(s)) if matches!(s.as_str(), "executing" | "outcome_unknown") => {
                ("projected", "legacy_force_cancel", None)
            }
            None => return Ok(None),
            Some(Value::String(s)) if s == "claimed" => return Ok(None),
            _ => return Err(UNREADABLE),
        },
        "pending"
        | "scheduled"
        | "retrying"
        | "failed"
        | "completed"
        | "expired"
        | "dead"
        | "resolved_non_success"
            if lease.is_none() =>
        {
            return Ok(None)
        }
        _ => return Err(UNREADABLE),
    };
    Ok(Some(Uncertainty {
        source,
        reason,
        since,
    }))
}

fn project(
    handle: &Value,
    id: &str,
    pair: store::Pair,
    queue: Option<&str>,
    sample: i64,
) -> QueryResult<Option<Json>> {
    let Some(primary) = pair.primary.map_err(|_| UNREADABLE)? else {
        return Ok(None); // TTL or cleanup after the key walk.
    };
    let Value::Map(data) = primary.value() else {
        return Err(UNREADABLE);
    };
    let text = |name: &str| match data.get(name) {
        Some(Value::String(s)) if !s.is_empty() => Some(s.as_str()),
        _ => None,
    };
    let number = |name: &str| match data.get(name) {
        Some(Value::Int(n)) if *n >= 0 => Some(*n),
        _ => None,
    };
    if let Some(filter) = queue {
        if text("queue").ok_or(UNREADABLE)? != filter {
            return Ok(None);
        }
    }
    let lease = pair.lease.map_err(|_| UNREADABLE)?;
    let Some(Uncertainty {
        source,
        reason,
        since,
    }) = uncertainty(id, &data, lease.as_ref())?
    else {
        return Ok(None);
    };
    let status = text("status").ok_or(UNREADABLE)?;
    // Correlation and the precondition for a write are separate. Legacy
    // attempts can lack a token but still have an exact stored snapshot.
    let attempt_id = kv::job_leases::resolution::attempt_id(&data);
    let mut observation = kv::job_leases::resolution::observation(id, &primary, &data);
    if pair.ownership_marker {
        observation = None;
    } else if let (Some(_), Some(key)) = (&observation, text("pending_key")) {
        if store::pending(handle, key).map_err(|_| UNAVAILABLE)? {
            observation = None;
        }
    }
    let mut row = json!({
        "id": id,
        "type": text("type"),
        "queue": text("queue"),
        "batch_id": text("batch_id"),
        "status": "outcome_unknown",
        "stored_status": status,
        "source": source,
        "reason": reason,
        "attempt_id": attempt_id,
        "worker_id": text("worker_id"),
        "recorded_failures": number("attempts"),
        "manual_retries": number("retry_manually"),
        "created_at_ms": millis(text("created_at")),
        "last_failed_at_ms": millis(text("failed_at")),
        "unknown_since_ms": since,
        "age_ms": since.filter(|t| *t <= sample).map(|t| sample - t),
        "next_action": "verify_external_effects",
        "observation_id": observation,
        "can_resolve": observation.is_some(),
        "can_replay": false,
    });
    // Pre-upgrade job options could occupy this name, but were always
    // scalars. Do not mistake one for evidence or hide an unrelated attempt.
    if let Some(raw @ Value::Array(_)) = data.get("child_admissions") {
        row["child_admissions"] =
            super::outcome::projection(raw, reason, text("claim_token")).ok_or(UNREADABLE)?;
    } else if reason
        .strip_prefix("on_failure_")
        .unwrap_or(reason)
        .starts_with("child_")
    {
        return Err(UNREADABLE);
    }
    Ok(Some(row))
}
