//! Evidence belongs to one synchronous worker invocation, not to a Redis
//! connection, a reusable interpreter or the error string an application sees.
use super::{kv, Value};
use crate::stdlib::concurrent::{CancelToken, CURRENT_CANCEL_TOKEN};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

// One failing bulk call can have 9,999 confirmed creations and an
// unconfirmed final candidate. Bound repeated caught failures as well.
pub(super) const MAX_BATCH_SIZE: usize = 10_000;

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Admission {
    Unconfirmed {
        candidate_id: String,
    },
    SealUnconfirmed {
        batch_id: String,
    },
    Partial {
        failed_index: usize,
        created_ids: Vec<String>,
    },
    Truncated,
}

impl Admission {
    fn ids(&self) -> &[String] {
        match self {
            Self::Unconfirmed { candidate_id } => std::slice::from_ref(candidate_id),
            Self::SealUnconfirmed { batch_id } => std::slice::from_ref(batch_id),
            Self::Partial { created_ids, .. } => created_ids,
            Self::Truncated => &[],
        }
    }
}

// Never forward arbitrary persisted fields through the redacted API.
pub(super) fn projection(
    raw: &Value,
    reason: &str,
    claim_token: Option<&str>,
) -> Option<serde_json::Value> {
    let Value::Array(items) = raw else {
        return None;
    };
    if items.is_empty() || items.len() > MAX_BATCH_SIZE + 1 {
        return None;
    }
    let records: Vec<Admission> = serde_json::from_value(kv::value_to_json_public(raw)).ok()?;
    let reason = reason.strip_prefix("on_failure_").unwrap_or(reason);
    let mut matched = !reason.starts_with("child_");
    let mut remaining = MAX_BATCH_SIZE;
    for (i, record) in records.iter().enumerate() {
        match record {
            Admission::Partial {
                failed_index,
                created_ids,
            } if created_ids.is_empty()
                || created_ids.len() > *failed_index
                || *failed_index >= MAX_BATCH_SIZE =>
            {
                return None
            }
            Admission::Unconfirmed { .. } => matched |= reason == "child_admission_unconfirmed",
            Admission::SealUnconfirmed { .. } => matched |= reason == "child_seal_unconfirmed",
            Admission::Partial { .. } => matched |= reason == "child_admission_partial",
            Admission::Truncated => {
                // The last cause may be in an omitted group. A first call
                // always fits, so a lone or non-final marker is invalid.
                if i == 0 || i + 1 != records.len() {
                    return None;
                }
                matched = true;
            }
        }
        remaining = remaining.checked_sub(record.ids().len())?;
        for id in record.ids() {
            if Some(id.as_str()) == claim_token
                || uuid::Uuid::parse_str(id).ok()?.to_string() != *id
            {
                return None;
            }
        }
    }
    if !matched {
        return None;
    }
    serde_json::to_value(records).ok()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Issue {
    SetupTimeout,
    JobStoreTimeout,
    ReplyLost,
    CleanupInterrupted,
    ControlUnconfirmed,
    ChildUnconfirmed,
    ChildPartial,
    SealUnconfirmed,
}

impl Issue {
    fn reasons(self) -> [&'static str; 2] {
        match self {
            Self::ControlUnconfirmed => [
                "job_control_unconfirmed",
                "on_failure_job_control_unconfirmed",
            ],
            Self::ChildUnconfirmed => [
                "child_admission_unconfirmed",
                "on_failure_child_admission_unconfirmed",
            ],
            Self::ChildPartial => [
                "child_admission_partial",
                "on_failure_child_admission_partial",
            ],
            Self::SealUnconfirmed => [
                "child_seal_unconfirmed",
                "on_failure_child_seal_unconfirmed",
            ],
            Self::SetupTimeout => ["kv_setup_timeout", "on_failure_kv_setup_timeout"],
            Self::JobStoreTimeout => ["job_store_timeout", "on_failure_job_store_timeout"],
            Self::ReplyLost => ["kv_reply_lost", "on_failure_kv_reply_lost"],
            Self::CleanupInterrupted => [
                "kv_cleanup_interrupted",
                "on_failure_kv_cleanup_interrupted",
            ],
        }
    }
}

pub(super) fn known_reason(reason: &str) -> Option<&'static str> {
    [
        Issue::SetupTimeout,
        Issue::JobStoreTimeout,
        Issue::ReplyLost,
        Issue::CleanupInterrupted,
        Issue::ControlUnconfirmed,
        Issue::ChildUnconfirmed,
        Issue::ChildPartial,
        Issue::SealUnconfirmed,
    ]
    .into_iter()
    .flat_map(Issue::reasons)
    .chain(["job_timeout", "on_failure_panic"])
    .find(|&r| r == reason)
}

#[derive(Default)]
struct Evidence {
    cancel: Option<Arc<CancelToken>>,
    admissions: Vec<Admission>,
    ids: usize,
    last: Option<Issue>,
    deferred: Option<Issue>,
}

thread_local! {
    static ACTIVE: RefCell<Option<Evidence>> = const { RefCell::new(None) };
}

// Capture on the invoking thread, never on a shared connection or a
// blocking bridge thread. Queue maintenance has no application scope.
pub(crate) fn invocation_cancel() -> Option<Arc<CancelToken>> {
    ACTIVE.with_borrow(|active| active.as_ref()?.cancel.clone())
}

struct Scope(Option<Evidence>);
impl Drop for Scope {
    fn drop(&mut self) {
        ACTIVE.set(self.0.take());
    }
}

fn observe<T>(run: impl FnOnce() -> T) -> (T, Evidence) {
    let _scope = Scope(ACTIVE.replace(Some(Evidence {
        cancel: CURRENT_CANCEL_TOKEN.with_borrow(Clone::clone),
        ..Evidence::default()
    })));
    let result = run();
    (result, ACTIVE.take().expect("worker invocation"))
}

// Record on the calling thread after the blocking bridge has joined. A
// later successful operation does not confirm a previously interrupted one.
pub(crate) fn interrupted(issue: Issue) {
    ACTIVE.with_borrow_mut(|active| {
        if let Some(evidence) = active {
            evidence.last = Some(issue);
        }
    });
}

// The interpreter discards errors raised by defer. A defer can re-raise
// a previously caught error without doing I/O itself. Never compare text.
pub(crate) fn defer_failed() {
    ACTIVE.with_borrow_mut(|active| {
        if let Some(evidence) = active {
            if matches!(evidence.deferred, None | Some(Issue::JobStoreTimeout)) {
                evidence.deferred = evidence.last;
            }
        }
    });
}

fn admission(issue: Issue, build: impl FnOnce() -> Admission) {
    ACTIVE.with_borrow_mut(|active| {
        let Some(evidence) = active else { return };
        evidence.last = Some(issue);
        if matches!(evidence.admissions.last(), Some(Admission::Truncated)) {
            return;
        }
        let record = build();
        evidence.ids += record.ids().len();
        evidence.admissions.push(if evidence.ids > MAX_BATCH_SIZE {
            Admission::Truncated
        } else {
            record
        });
    });
}

// A guarded write can time out and still be proved by its own receipt.
// Only discard a fallback reason added during that synchronous operation,
// never a prior timeout or more specific evidence. No user callbacks here.
pub(crate) struct StoreCall {
    started_clean: bool,
}

impl StoreCall {
    pub(crate) fn begin() -> Self {
        Self {
            started_clean: ACTIVE.with_borrow(|a| a.as_ref().is_some_and(|e| e.last.is_none())),
        }
    }

    pub(crate) fn discard_timeout(self) {
        if !self.started_clean {
            return;
        }
        ACTIVE.with_borrow_mut(|active| {
            if let Some(evidence) = active {
                evidence
                    .last
                    .take_if(|issue| *issue == Issue::JobStoreTimeout);
            }
        });
    }
}

// A timeout even on a read can follow an external effect. Keep any more
// specific evidence (e.g. a control write whose reply did not arrive).
pub(crate) fn job_store_timeout() {
    ACTIVE.with_borrow_mut(|active| {
        if let Some(evidence) = active {
            evidence.last.get_or_insert(Issue::JobStoreTimeout);
        }
    });
}

pub(crate) fn control_unconfirmed() {
    interrupted(Issue::ControlUnconfirmed);
}

pub(crate) fn unconfirmed(id: &str) {
    admission(Issue::ChildUnconfirmed, || Admission::Unconfirmed {
        candidate_id: id.to_owned(),
    });
}

pub(crate) fn seal_unconfirmed(id: &str) {
    admission(Issue::SealUnconfirmed, || Admission::SealUnconfirmed {
        batch_id: id.to_owned(),
    });
}

pub(super) fn partial(failed_index: usize, created_ids: Vec<String>) {
    if !created_ids.is_empty() {
        admission(Issue::ChildPartial, || Admission::Partial {
            failed_index,
            created_ids,
        });
    }
}

pub(crate) struct Decision {
    pub(crate) reason: Option<&'static str>,
    admissions: Vec<Admission>,
}

impl Decision {
    pub(crate) fn attach(self, job: &mut HashMap<String, Value>) {
        if !self.admissions.is_empty() {
            job.insert(
                "child_admissions".into(),
                kv::json_to_value_public(&serde_json::json!(self.admissions)),
            );
        }
    }
}

pub(crate) fn perform<T, E>(run: impl FnOnce() -> Result<T, E>) -> (Result<T, E>, Decision) {
    let (result, evidence) = observe(run);
    // Returning a language Err is a normal return, not a raised failure.
    let cause = if result.is_err() {
        evidence.last
    } else {
        evidence.deferred
    };
    (
        result,
        Decision {
            reason: cause.map(|issue| issue.reasons()[0]),
            admissions: evidence.admissions,
        },
    )
}

pub(super) fn handler(run: impl FnOnce() -> bool) -> Decision {
    let (panicked, evidence) = observe(run);
    // A normal handler return would still replay the failed body. Unlike a
    // successful perform, it cannot authorize repeating an uncertain effect.
    Decision {
        reason: evidence
            .last
            .map(|issue| issue.reasons()[1])
            .or(panicked.then_some("on_failure_panic")),
        admissions: evidence.admissions,
    }
}
