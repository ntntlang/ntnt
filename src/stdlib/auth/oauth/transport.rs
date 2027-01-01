use super::NTNT_USER_AGENT;
use crate::error::{IntentError, Result};
use crate::stdlib::http;
use reqwest::{Method, Url};
use serde_json::Value;
use std::io::Read;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(15);
const MAX_BYTES: usize = 1024 * 1024;

pub(super) enum Request<'a> {
    Discovery,
    Form(&'a [(&'a str, &'a str)]),
    UserInfo(&'a str),
}

pub(super) fn json(operation: &'static str, endpoint: &str, request: Request<'_>) -> Result<Value> {
    let expires = Instant::now() + TIMEOUT;
    let limit = MAX_BYTES.min(http::configured_response_size());
    // Network errors can contain URLs. Provider errors and even JSON parse
    // errors may quote the response. Report only our operation and safe facts.
    let fail = |reason: &str| {
        IntentError::runtime_error(format!("[auth] {operation}: {reason}")).without_source()
    };
    let url = Url::parse(endpoint).map_err(|_| fail("invalid endpoint"))?;
    if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
        return Err(fail("endpoint must not include credentials or a fragment"));
    }
    let method = match request {
        Request::Form(_) => Method::POST,
        _ => Method::GET,
    };
    let builder = http::oauth_request(method, url, expires)
        .map_err(fail)?
        .header(reqwest::header::ACCEPT, "application/json")
        .header(reqwest::header::USER_AGENT, NTNT_USER_AGENT);
    let builder = match request {
        Request::Discovery => builder,
        Request::Form(fields) => builder.form(fields),
        Request::UserInfo(token) => builder.bearer_auth(token),
    };
    let remaining = || {
        expires
            .checked_duration_since(Instant::now())
            .filter(|t| !t.is_zero())
            .ok_or_else(|| fail("deadline exceeded"))
    };
    let response = builder.timeout(remaining()?).send().map_err(|err| {
        fail(if err.is_timeout() {
            "deadline exceeded"
        } else {
            "request failed"
        })
    })?;
    if !response.status().is_success() {
        return Err(fail(&format!("HTTP {}", response.status().as_u16())));
    }
    let json = read_json(response, limit).map_err(fail)?;
    remaining()?;
    // A profile may include a null extension claim. A grant must never mix
    // an error member with tokens, even when the member is null.
    if let Some(error) = json.get("error") {
        if !matches!(request, Request::UserInfo(_)) || !error.is_null() {
            return Err(fail("provider did not return a successful response"));
        }
    }
    Ok(json)
}

fn read_json(response: impl Read, limit: usize) -> std::result::Result<Value, &'static str> {
    let mut bytes = Vec::new();
    response
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "response read failed")?;
    if bytes.len() > limit {
        return Err("response too large");
    }
    let json: Value = serde_json::from_slice(&bytes).map_err(|_| "invalid JSON response")?;
    if !json.is_object() {
        return Err("provider did not return a successful response");
    }
    Ok(json)
}

#[test]
fn oversized_json_stops_at_the_first_excess_byte_before_parsing() {
    let mut body = std::io::Cursor::new(b"not JSON and not consumed");
    assert_eq!(read_json(&mut body, 5).unwrap_err(), "response too large");
    assert_eq!(body.position(), 6);
    assert!(read_json(&b"{}"[..], 2).is_ok());
    assert_eq!(
        read_json(&b"x"[..], 2).unwrap_err(),
        "invalid JSON response"
    );
}
