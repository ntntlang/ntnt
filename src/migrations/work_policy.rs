//! Runtime policy belongs to one command and to the exact plan it reviewed.
//! Old approvals retain their bounds. An absent limit in a new manifest is
//! not evidence of an operator choosing the old default.
use super::inventory::CapturedInputs;
use serde_json::{json, Value};
use std::{future::Future, time::Duration};

pub(super) const FORMAT: &str = "operator-v1";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WorkPolicy {
    Legacy,
    Operator(Option<Duration>),
}

tokio::task_local! { static POLICY: WorkPolicy; }
impl WorkPolicy {
    pub(super) fn current() -> Self {
        POLICY.try_with(|p| *p).unwrap_or(Self::Legacy)
    }
    pub(super) async fn scope<F: Future>(self, future: F) -> F::Output {
        POLICY.scope(self, future).await
    }
    pub(super) fn new_plan(inputs: &CapturedInputs) -> Self {
        let explicit = inputs
            .document
            .get("databases")
            .and_then(|dbs| dbs.get(&inputs.database_name))
            .and_then(|db| db.get("limits"))
            .and_then(|limits| limits.get("statement_seconds"));
        Self::Operator(explicit.map(|_| inputs.limits().statement()))
    }
    /// Never take the duration from an unvalidated plan. The format selects
    /// semantics; the value is derived from the independently captured file.
    pub(super) fn for_descriptor(inputs: &CapturedInputs, plan: &Value) -> Self {
        if plan["execution"]["limits"].get("runtime").is_some() {
            Self::new_plan(inputs)
        } else {
            Self::Legacy
        }
    }
    pub(super) fn statement(self, legacy: Duration) -> Option<Duration> {
        match self {
            Self::Legacy => Some(legacy),
            Self::Operator(limit) => limit,
        }
    }
    /// New limits apply to work, not to the sum of independent migrations.
    pub(super) fn outer(self, legacy: Duration) -> Option<Duration> {
        (self == Self::Legacy).then_some(legacy)
    }
    pub(super) fn descriptor(self, inputs: &CapturedInputs) -> Option<Value> {
        match self {
            Self::Legacy => inputs.plan_limits(),
            Self::Operator(limit) => {
                let mut v =
                    json!({"runtime":FORMAT,"statement_seconds":limit.map(|l| l.as_secs())});
                if inputs.config.engine == "postgresql" {
                    v["migrator_wait_seconds"] = json!(inputs.limits().migrator_wait().as_secs());
                }
                Some(v)
            }
        }
    }
}
