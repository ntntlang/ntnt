//! A limit on how many values a handler parses out of one request body.
//!
//! A parsed value takes far more memory than the few bytes that can spell it,
//! so a byte limit alone doesn't bound what parsing a body costs. Counting
//! values does, and leaves large uploads and long strings alone.

use crate::error::{IntentError, Result};
use std::cell::Cell;
use std::sync::OnceLock;

const DEFAULT_MAX_BODY_VALUES: usize = 500_000;

thread_local! {
    static BODY_LEN: Cell<usize> = const { Cell::new(0) };
}

/// Marks this thread as handling a request whose body has this many bytes,
/// until dropped.
pub(crate) struct BodyScope(usize);

impl BodyScope {
    pub(crate) fn enter(body_len: usize) -> Self {
        Self(BODY_LEN.replace(body_len))
    }
}

impl Drop for BodyScope {
    fn drop(&mut self) {
        BODY_LEN.set(self.0);
    }
}

/// Body length of the request handled on this thread, or 0. Tasks take it along.
pub(crate) fn current_body_len() -> usize {
    BODY_LEN.get()
}

fn max_body_values() -> usize {
    static MAX: OnceLock<usize> = OnceLock::new();
    *MAX.get_or_init(|| {
        std::env::var("NTNT_MAX_BODY_VALUES")
            .ok()
            .and_then(|value| value.trim().parse().ok())
            .filter(|max| *max > 0)
            .unwrap_or(DEFAULT_MAX_BODY_VALUES)
    })
}

/// How many values may be parsed from `text`. Text longer than the request
/// body can't have come from it (a file, a `fetch()` response) and has no
/// limit. Comparing lengths also covers a trimmed or extracted part of the body.
pub(crate) fn limit_for(text: &str) -> usize {
    if text.len() <= current_body_len() {
        max_body_values()
    } else {
        usize::MAX
    }
}

/// Log a refusal and describe it. An application can discard the message, so
/// the log line names the setting too.
pub(crate) fn refuse(what: &str) -> String {
    let message = format!(
        "Request body has more than {} {what}. Set NTNT_MAX_BODY_VALUES to allow more",
        max_body_values()
    );
    eprintln!("[WARN] {message}.");
    message
}

/// Refuse URL-encoded text with too many fields before decoding any.
pub(crate) fn check_form_fields(text: &str) -> Result<()> {
    let fields = text.split('&').filter(|pair| !pair.is_empty()).count();
    if fields > limit_for(text) {
        return Err(IntentError::runtime_error(refuse("form fields")));
    }
    Ok(())
}
