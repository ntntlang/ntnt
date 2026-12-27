//! Keep the raw browser target intact. OAuth state owns it until callback;
//! only the one-time first-party exchange may carry it back to the browser.
use super::*;

const MAX_RETURN_TO_BYTES: usize = 2048;

/// Validate the browser's spelling without decoding or rebuilding its query.
pub(super) fn safe_return_to(value: &str, config: Option<&AuthConfig>) -> Option<String> {
    if value.len() > MAX_RETURN_TO_BYTES || !value.starts_with('/') {
        return None;
    }
    let path = value.split(['?', '#']).next()?;
    // Browsers treat backslashes as slashes in a path and resolve encoded dots.
    if path.contains("//") || path.contains('\\') || value.matches('#').count() > 1 {
        return None;
    }
    for segment in path.split('/') {
        if matches!(
            segment.to_ascii_lowercase().replace("%2e", ".").as_str(),
            "." | ".."
        ) {
            return None;
        }
    }
    let bytes = value.as_bytes();
    for (i, &byte) in bytes.iter().enumerate() {
        match byte {
            b'%' if !bytes.get(i + 1..i + 3)?.iter().all(u8::is_ascii_hexdigit) => return None,
            b'"' | b'<' | b'>' => return None,
            _ if !byte.is_ascii_graphic() => return None,
            _ => {}
        }
    }
    let prefix = config
        .map(routes::auth_route_prefix)
        .unwrap_or_else(|| "/auth".into());
    if path == prefix || path.starts_with(&format!("{prefix}/")) {
        return None;
    }
    Some(value.to_owned())
}

/// Unlike the router's canonical path, preserve trailing slashes. The server
/// removes exactly one '?' delimiter; a second '?' is part of the query.
fn request_return_to(request: &Value, config: &AuthConfig) -> Option<String> {
    let Value::Map(map) = request else {
        return None;
    };
    let (Value::String(method), Value::String(path)) = (map.get("method")?, map.get("path")?)
    else {
        return None;
    };
    if !method.eq_ignore_ascii_case("GET") && !method.eq_ignore_ascii_case("HEAD") {
        return None;
    }
    // The bridge exposes an empty query for both `/x` and `/x?`. Use the
    // URL only to distinguish them, never as the source of a redirect host.
    let trailing_query = matches!(map.get("url"), Some(Value::String(url)) if url.ends_with('?'));
    match map.get("query") {
        None | Some(Value::Unit) => safe_return_to(path, Some(config)),
        Some(Value::String(q)) if q.is_empty() && !trailing_query => {
            safe_return_to(path, Some(config))
        }
        Some(Value::String(q)) if path.len() + q.len() < MAX_RETURN_TO_BYTES => {
            safe_return_to(&format!("{path}?{q}"), Some(config))
        }
        _ => None,
    }
}

pub(super) fn with_return_to(url: &str, destination: Option<&str>) -> String {
    let Some(page) = destination else {
        return url.to_owned();
    };
    let separator = if url.contains('?') { '&' } else { '?' };
    // Keep slashes readable. A literal %2F is already escaped as %252F.
    let encoded = urlencoding::encode(page).replace("%2F", "/");
    format!("{url}{separator}return_to={encoded}")
}

pub(super) fn request_sign_in_url(request: &Value, config: &AuthConfig, path: &str) -> String {
    if !config.return_to_requested_url {
        return path.to_owned();
    }
    with_return_to(path, request_return_to(request, config).as_deref())
}

fn destination_arg(
    value: &Value,
    config: Option<&AuthConfig>,
    function: &str,
) -> Result<Option<String>> {
    let invalid = || {
        IntentError::type_error(format!(
            "[auth] {function}() destination must be a string or None"
        ))
    };
    let text = match value {
        Value::String(text) => text,
        Value::Unit => return Ok(None),
        Value::EnumValue {
            enum_name,
            variant,
            values,
        } if enum_name == "Option" => match (variant.as_str(), values.as_slice()) {
            ("None", []) => return Ok(None),
            ("Some", [Value::String(text)]) => text,
            _ => return Err(invalid()),
        },
        _ => return Err(invalid()),
    };
    Ok(safe_return_to(text, config))
}

pub(super) fn validate_arg(args: &[Value]) -> Result<Value> {
    let [value] = args else {
        return Err(IntentError::type_error(
            "[auth] safe_return_to() requires a destination",
        ));
    };
    let page = destination_arg(value, get_auth_config().as_ref(), "safe_return_to")?;
    Ok(page.map_or_else(make_none, |value| make_some(Value::String(value))))
}

pub(super) fn local_sign_in_path(path: &str) -> bool {
    path.starts_with('/')
        && !path.starts_with("//")
        && !path
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '\\' | '#'))
}

pub(super) fn sign_in_url(args: &[Value]) -> Result<Value> {
    let config = get_auth_config().ok_or_else(|| {
        IntentError::runtime_error(
            "[auth] Auth not initialized. Call enable_auth() before sign_in_url().",
        )
    })?;
    let (input, path) = match args {
        [input] => (input, routes::auth_route_prefix(&config)),
        [input, Value::String(path)] if local_sign_in_path(path) => (input, path.clone()),
        [_, _] => {
            return Err(IntentError::type_error(
                "[auth] sign_in_url() path must be a local path such as \"/login\"",
            ))
        }
        _ => {
            return Err(IntentError::type_error(
                "[auth] sign_in_url() requires a destination and an optional path",
            ))
        }
    };
    if is_http_request_value(input) {
        return Ok(Value::String(request_sign_in_url(input, &config, &path)));
    }
    let page = destination_arg(input, Some(&config), "sign_in_url")?;
    let destination = page.as_deref().filter(|_| config.return_to_requested_url);
    Ok(Value::String(with_return_to(&path, destination)))
}

type HmacSha256 = Hmac<Sha256>;

fn exchange_return_mac(secret: &str, exchange_token: &str, destination: &str) -> HmacSha256 {
    let mut mac =
        HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC can accept key of any size");
    mac.update(b"ntnt-auth-return-to\0");
    mac.update(exchange_token.as_bytes());
    mac.update(b"\0");
    mac.update(destination.as_bytes());
    mac
}

/// The exchange token is single-use. Signing the pair prevents substituting
/// another tab's destination without adding a second storage migration.
pub(super) fn exchange_url(
    config: &AuthConfig,
    callback: &str,
    token: &str,
    page: Option<&str>,
) -> String {
    let url = format!("{callback}?exchange={token}");
    let Some(page) = page
        .filter(|_| config.return_to_requested_url)
        .and_then(|page| safe_return_to(page, Some(config)))
    else {
        return url;
    };
    let tag = exchange_return_mac(&config.session_secret, token, &page)
        .finalize()
        .into_bytes();
    format!(
        "{}&return_sig={}",
        with_return_to(&url, Some(&page)),
        hex::encode(tag)
    )
}

pub(super) fn exchange_destination(
    config: &AuthConfig,
    token: &str,
    page: Option<&str>,
    tag: Option<&str>,
) -> Option<String> {
    if !config.return_to_requested_url {
        return None;
    }
    let page = safe_return_to(page?, Some(config))?;
    let mut signature = [0; 32];
    hex::decode_to_slice(tag?, &mut signature).ok()?;
    exchange_return_mac(&config.session_secret, token, &page)
        .verify_slice(&signature)
        .ok()?;
    Some(page)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config_with_prefix(prefix: &str) -> AuthConfig {
        AuthConfig {
            route_prefix: prefix.to_string(),
            ..AuthConfig::default()
        }
    }

    #[test]
    fn accepts_local_paths_with_query_and_fragment_unchanged() {
        for destination in [
            "/",
            "/reports/42",
            "/reports/42/",
            "/reports/42?view=history",
            "/reports/42?view=history&tag=a&tag=b",
            "/search?q=a%20b+c&next=%2Fhome&empty=&flag",
            "/files/caf%C3%A9?filter[name]=x&sort=-date",
            "/reports/42?view=history#comments",
            "/a:b@c!$'()*,;=~-._",
            "/authors",
            "/auth-help",
            "/reports?return_to=/auth",
            // Characters browsers send unescaped come back as sent.
            "/files/a|b^c?q={x}&r=`t`&s=^",
            "/x?path=C:\\Users&ids=[1]#notes\\2",
        ] {
            assert_eq!(
                safe_return_to(destination, None).as_deref(),
                Some(destination),
                "{destination}"
            );
        }
    }

    #[test]
    fn rejects_destinations_that_can_leave_the_site_or_loop() {
        for destination in [
            "",
            "reports",
            "https://evil.example/",
            "http:/evil.example",
            "javascript:alert(1)",
            "//evil.example",
            "///evil.example",
            "/\\evil.example",
            "/\\/evil.example",
            "/./evil",
            "/.//evil.example",
            "/a/../b",
            "/a/%2e%2E/b",
            "/a/.%2e/b",
            "/a//b",
            "/a\\b",
            "/a b",
            "/a\tb",
            "/a\r\nSet-Cookie: x=1",
            "/a\0",
            "/a\u{7f}",
            "/caf\u{e9}",
            "/a<script>",
            "/a\"b",
            "/x?q=<b>",
            "/x?q=a\"b",
            "/x?q=a b",
            "/a%",
            "/a%2",
            "/a%zz",
            "/a#b#c",
            "/auth",
            "/auth/",
            "/auth?x=1",
            "/auth/google",
            "/auth/google/callback?code=x",
            "/auth/logout",
        ] {
            assert_eq!(safe_return_to(destination, None), None, "{destination:?}");
        }
        let longest = format!("/{}", "a".repeat(MAX_RETURN_TO_BYTES - 1));
        assert_eq!(safe_return_to(&longest, None), Some(longest.clone()));
        assert_eq!(safe_return_to(&format!("{longest}a"), None), None);
    }

    #[test]
    fn rejects_the_configured_auth_route_prefix_only() {
        let config = config_with_prefix("/account/sign-in");
        for destination in [
            "/account/sign-in",
            "/account/sign-in/github",
            "/account/sign-in?return_to=/x",
        ] {
            assert_eq!(safe_return_to(destination, Some(&config)), None);
        }
        for destination in ["/auth", "/account", "/account/sign-in-help"] {
            assert_eq!(
                safe_return_to(destination, Some(&config)).as_deref(),
                Some(destination)
            );
        }
    }

    #[test]
    fn request_targets_require_a_raw_query_and_fit_the_same_limit() {
        let config = AuthConfig::default();
        let target = |query| {
            request_return_to(
                &Value::Map(HashMap::from([
                    ("method".into(), Value::String("get".into())),
                    ("path".into(), Value::String("/".into())),
                    ("query".into(), query),
                ])),
                &config,
            )
        };
        assert_eq!(target(Value::Map(HashMap::new())), None);
        assert_eq!(
            target(Value::String("a".repeat(MAX_RETURN_TO_BYTES - 2)))
                .unwrap()
                .len(),
            MAX_RETURN_TO_BYTES
        );
        assert_eq!(
            target(Value::String("a".repeat(MAX_RETURN_TO_BYTES - 1))),
            None
        );
    }

    #[test]
    fn exchange_signature_is_specific_to_the_page_token_and_secret() {
        let mut config = AuthConfig {
            return_to_requested_url: true,
            ..AuthConfig::default()
        };
        let url = exchange_url(&config, "/auth/x/callback", "a", Some("/report"));
        let (_, tag) = url.split_once("&return_sig=").unwrap();
        for (token, page, signature, expected) in [
            ("a", "/report", Some(tag), Some("/report")),
            ("b", "/report", Some(tag), None),
            ("a", "/other", Some(tag), None),
            ("a", "/report", None, None),
            ("a", "/report", Some("zz"), None),
            ("a", "/report", Some(""), None),
        ] {
            assert_eq!(
                exchange_destination(&config, token, Some(page), signature).as_deref(),
                expected
            );
        }
        config.return_to_requested_url = false;
        assert_eq!(
            exchange_destination(&config, "a", Some("/report"), Some(tag)),
            None
        );
        config.return_to_requested_url = true;
        config.route_prefix = "/report".into();
        assert_eq!(
            exchange_destination(&config, "a", Some("/report"), Some(tag)),
            None
        );
        config.route_prefix = "/auth".into();
        config.session_secret = "different".into();
        assert_eq!(
            exchange_destination(&config, "a", Some("/report"), Some(tag)),
            None
        );
    }
}
