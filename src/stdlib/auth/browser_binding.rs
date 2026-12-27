//! Ties an OAuth sign-in to the browser that started it.
//!
//! Without this, someone can start a sign-in with their own account and send
//! the last step to a visitor, whose browser is then signed in to the wrong
//! account. The browser gets a random value in a cookie, and `state` and the
//! exchange token end in its hash.

use super::cookies::build_oauth_browser_cookie;
use super::request_helpers::{get_host_and_proto, normalized_host, request_header};
use super::routes::{auth_route_path, request_param};
use super::utils::redirect_response;
use super::AuthConfig;
use crate::interpreter::Value;
use sha2::{Digest, Sha256};

/// Added when a visitor is sent to the site's own address, so that a proxy
/// that rewrites `Host` can't make it happen forever.
const ON_SITE: &str = "on_site";

pub(super) fn browser_cookie_name(config: &AuthConfig) -> String {
    format!("{}_oauth", config.cookie_name)
}

fn from_request(req: &Value, config: &AuthConfig) -> Option<String> {
    let name = browser_cookie_name(config);
    request_header(req, "cookie")?
        .split(';')
        .filter_map(|cookie| cookie.trim().split_once('='))
        .find(|(key, value)| *key == name && uuid::Uuid::parse_str(value).is_ok())
        .map(|(_, value)| value.to_string())
}

fn digest(browser: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(b"ntnt-oauth-browser:");
    hash.update(browser.as_bytes());
    hex::encode(&hash.finalize()[..16])
}

/// `token` for the browser that made this request, and the cookie to send it.
/// A second sign-in in another tab keeps the same value, so both can finish.
pub(super) fn bind(
    token: &str,
    req: &Value,
    config: &AuthConfig,
) -> Result<(String, String), String> {
    let browser = from_request(req, config).unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let cookie = build_oauth_browser_cookie(config, &browser)?;
    Ok((format!("{token}.{}", digest(&browser)), cookie))
}

/// Whether `token` was made for the browser that sent this request. One
/// without a hash was made before this check existed, or by `oauth_start`.
/// The store still has to know it.
pub(super) fn is_bound(token: &str, req: &Value, config: &AuthConfig) -> bool {
    let Some((_, hash)) = token.rsplit_once('.') else {
        return true;
    };
    let bound = from_request(req, config).is_some_and(|browser| hash == digest(&browser));
    if !bound {
        eprintln!("[auth] Sign-in refused: this browser didn't start it, or it blocks cookies");
    }
    bound
}

/// The provider sends the visitor back to `SITE_URL`. If they are on another
/// address of the same site, such as `www`, send them there first: a cookie
/// set here would be missing when they return.
pub(super) fn go_to_site(req: &Value, config: &AuthConfig, provider: &str) -> Option<Value> {
    let (host, proto) = get_host_and_proto(req);
    let here = normalized_host(&request_header(req, "host")?)?;
    if here.eq_ignore_ascii_case(&host) || request_param(req, "query_params", ON_SITE).is_some() {
        return None;
    }
    let query = match req {
        Value::Map(req) => match req.get("query") {
            Some(Value::String(query)) if !query.is_empty() => format!("{query}&"),
            _ => String::new(),
        },
        _ => String::new(),
    };
    let path = auth_route_path(config, provider);
    Some(redirect_response(
        &format!("{proto}://{host}{path}?{query}{ON_SITE}=1"),
        None,
    ))
}
