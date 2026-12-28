//! The built-in outcome terms in `docs/ial.toml` that need no glossary entry.
//! Text that is not exactly one of these forms is left to the looser matching
//! in `Glossary`.
use super::Assertion;
use crate::native_test::{parse_literal, NativeValue};
use std::cmp::Ordering;
use std::time::Duration;

pub(super) fn parse(text: &str) -> Option<Assertion> {
    let text = text.trim();
    let lower = text.to_ascii_lowercase();
    match lower.as_str() {
        "body is empty" => return Some(Assertion::BodyIsEmpty),
        "body is not empty" => return Some(Assertion::BodyIsNotEmpty),
        "response is valid json" => return Some(Assertion::BodyIsJson),
        "code passes lint" | "code quality passes" => return Some(Assertion::CodeQualityPassed),
        "is lowercase" => return Some(Assertion::IsLowercase),
        "is non-empty" => return Some(Assertion::IsNonEmpty),
        _ => {}
    }
    if let Some(class) = ["status: ", "status is ", "status "]
        .iter()
        .find_map(|prefix| lower.strip_prefix(prefix))
        .and_then(|rest| rest.trim().strip_suffix("xx"))
    {
        return matches!(class, "2" | "3" | "4" | "5")
            .then(|| Assertion::StatusClass(class.parse().unwrap_or_default()));
    }
    // Lowercasing ASCII keeps every byte offset.
    let after = |prefix: &str| {
        lower
            .starts_with(prefix)
            .then(|| text[prefix.len()..].trim())
    };
    if let Some(pattern) = after("body matches ") {
        return pattern_argument(pattern).map(Assertion::BodyMatches);
    }
    if let Some(limit) = after("response time < ") {
        let valid = placeholder(limit.trim_end_matches('s').trim_end_matches('m'))
            || time_limit(limit).is_some();
        return valid.then(|| Assertion::ResponseTimeUnder(limit.to_string()));
    }
    if let Some(chars) = after("uses only [").and_then(|rest| rest.strip_suffix(']')) {
        return (!chars.is_empty() && !chars.contains(']'))
            .then(|| Assertion::UsesOnlyChars(chars.to_string()));
    }
    type Build = fn(String) -> Assertion;
    let forms: [(&str, Build); 8] = [
        ("starts with ", Assertion::StartsWith),
        ("ends with ", Assertion::EndsWith),
        ("does not start with ", Assertion::DoesNotStartWith),
        ("does not end with ", Assertion::DoesNotEndWith),
        ("does not contain ", Assertion::DoesNotContain),
        ("length is at most ", Assertion::LengthAtMost),
        ("is at least ", Assertion::AtLeast),
        ("is at most ", Assertion::AtMost),
    ];
    forms
        .iter()
        .find_map(|(prefix, build)| argument(after(prefix)?).map(build))
}

/// One value: quoted, or a single bare word.
fn argument(text: &str) -> Option<String> {
    for quote in ['"', '\''] {
        if let Some(rest) = text.strip_prefix(quote) {
            return rest
                .strip_suffix(quote)
                .filter(|value| !value.is_empty() && !value.contains(quote))
                .map(str::to_string);
        }
    }
    (!text.is_empty() && !text.contains(char::is_whitespace)).then(|| text.to_string())
}

/// As [`argument`], but a pattern may contain its own quotes, and `r"..."` works.
fn pattern_argument(text: &str) -> Option<String> {
    let text = match text.strip_prefix('r') {
        Some(raw) if raw.starts_with('"') => raw,
        _ => text,
    };
    for quote in ['"', '\''] {
        if let Some(rest) = text.strip_prefix(quote) {
            return rest
                .strip_suffix(quote)
                .filter(|value| !value.is_empty())
                .map(str::to_string);
        }
    }
    argument(text)
}

fn placeholder(text: &str) -> bool {
    text.len() > 2 && text.starts_with('{') && text.ends_with('}')
}

/// `500ms` or `2s`.
fn time_limit(text: &str) -> Option<Duration> {
    let text = text.to_ascii_lowercase();
    let (number, scale) = match text.strip_suffix("ms") {
        Some(number) => (number, 1_000.0),
        None => (text.strip_suffix('s')?, 1.0),
    };
    let seconds = number.trim().parse::<f64>().ok()? / scale;
    Duration::try_from_secs_f64(seconds)
        .ok()
        .filter(|limit| !limit.is_zero())
}

/// Check one of the terms about a whole response. Returns whether it holds and,
/// if not, why.
pub(super) fn check_response(
    assertion: &Assertion,
    status: u16,
    body: &str,
    elapsed: Option<Duration>,
) -> (bool, String) {
    match assertion {
        Assertion::StatusClass(class) => (
            status / 100 == *class,
            format!("Expected a {class}xx status, got {status}"),
        ),
        Assertion::BodyIsEmpty => (body.is_empty(), "Body is not empty".to_string()),
        Assertion::BodyIsNotEmpty => (!body.is_empty(), "Body is empty".to_string()),
        Assertion::BodyIsJson => match serde_json::from_str::<serde::de::IgnoredAny>(body) {
            Ok(_) => (true, String::new()),
            Err(error) => (false, format!("Body is not valid JSON: {error}")),
        },
        Assertion::ResponseTimeUnder(limit) => match (time_limit(limit), elapsed) {
            (Some(limit), Some(elapsed)) => (
                elapsed < limit,
                format!("Response took {elapsed:.1?}, over the limit of {limit:?}"),
            ),
            (None, _) => (false, format!("Invalid time limit: '{limit}'")),
            (_, None) => (false, "Response time was not measured".to_string()),
        },
        _ => (false, "Not a check of a whole response".to_string()),
    }
}

/// Compare a number with a bound, without rounding a large Int. `Err` when
/// either is not a number.
pub(super) fn compare(result: &NativeValue, bound: &str) -> Result<Option<Ordering>, &'static str> {
    let number = |value: &NativeValue| matches!(value, NativeValue::Int(_) | NativeValue::Float(_));
    if !number(result) {
        return Err("This native predicate requires a number");
    }
    let bound = parse_literal(bound)
        .ok()
        .filter(number)
        .ok_or("The bound must be a number")?;
    let value = |value: &NativeValue| crate::ial::Value::Native(value.clone());
    Ok(value(result).numeric_cmp(&value(&bound)))
}
