//! Evidence belongs to one synchronous worker invocation, not to a Redis
//! connection, a reusable interpreter or the error string an application sees.
use std::cell::Cell;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KvIssue {
    SetupTimeout,
    ReplyLost,
    CleanupInterrupted,
}

impl KvIssue {
    fn reasons(self) -> [&'static str; 2] {
        match self {
            Self::SetupTimeout => ["kv_setup_timeout", "on_failure_kv_setup_timeout"],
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
        KvIssue::SetupTimeout,
        KvIssue::ReplyLost,
        KvIssue::CleanupInterrupted,
    ]
    .into_iter()
    .flat_map(KvIssue::reasons)
    .chain(["job_timeout", "on_failure_panic"])
    .find(|&r| r == reason)
}

#[derive(Clone, Copy, Default)]
struct Evidence {
    last: Option<KvIssue>,
    deferred: Option<KvIssue>,
}

thread_local! {
    static ACTIVE: Cell<Option<Evidence>> = const { Cell::new(None) };
}

struct Scope(Option<Evidence>);
impl Drop for Scope {
    fn drop(&mut self) {
        ACTIVE.set(self.0);
    }
}

fn observe<T>(run: impl FnOnce() -> T) -> (T, Evidence) {
    let _scope = Scope(ACTIVE.replace(Some(Evidence::default())));
    let result = run();
    (result, ACTIVE.get().expect("worker invocation"))
}

// Record on the calling thread after the blocking bridge has joined. A
// later successful operation does not confirm a previously interrupted one.
pub(crate) fn interrupted(issue: KvIssue) {
    if let Some(mut evidence) = ACTIVE.get() {
        evidence.last = Some(issue);
        ACTIVE.set(Some(evidence));
    }
}

// The interpreter discards errors raised by defer. A defer can re-raise
// a previously caught error without doing I/O itself. Never compare text.
pub(crate) fn defer_failed() {
    if let Some(mut evidence) = ACTIVE.get() {
        evidence.deferred = evidence.deferred.or(evidence.last);
        ACTIVE.set(Some(evidence));
    }
}

pub(crate) fn perform<T, E>(
    run: impl FnOnce() -> Result<T, E>,
) -> (Result<T, E>, Option<&'static str>) {
    let (result, evidence) = observe(run);
    // Returning a language Err is a normal return, not a raised failure.
    let cause = if result.is_err() {
        evidence.last
    } else {
        evidence.deferred
    };
    (result, cause.map(|issue| issue.reasons()[0]))
}

pub(super) fn handler(run: impl FnOnce() -> bool) -> Option<&'static str> {
    let (panicked, evidence) = observe(run);
    // A normal handler return would still replay the failed body. Unlike a
    // successful perform, it cannot authorize repeating an uncertain effect.
    evidence
        .last
        .map(|issue| issue.reasons()[1])
        .or(panicked.then_some("on_failure_panic"))
}
