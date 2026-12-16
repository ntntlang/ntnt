//! Opt-in return to the requested local page after sign-in (#545).
//!
//! A destination is a local path with an optional query (and a fragment when
//! an app captured one itself), in the raw form a browser sends. It enters a
//! sign-in attempt as the `return_to` query parameter and is checked with
//! [`safe_return_to`] wherever it is read. OAuth sign-in stores it with the
//! attempt's OAuth state, so it never reaches the identity provider, belongs
//! to one attempt and is consumed with that state. The exchange step carries
//! it in a first-party URL signed for that step's one-time token.
use super::*;

/// The query parameter or form field that carries a destination.
pub(super) const RETURN_TO_PARAM: &str = "return_to";
/// Signature binding a destination to one OAuth exchange token.
pub(super) const RETURN_SIG_PARAM: &str = "return_sig";
/// Longest destination accepted, in bytes. A longer one falls back to the
/// configured page: it is carried through several URLs during sign-in.
pub(super) const MAX_RETURN_TO_BYTES: usize = 2048;

/// Whether the byte at `index` may appear in a destination; `in_path` says
/// it comes before the query and fragment. Printable ASCII is accepted, so
/// every character a browser sends unescaped in a request target (`|` and
/// `^` in a path, `{` and `}` in a query) comes back as sent. Browsers always
/// escape `"`, `<` and `>`. They read `\` in a path as `/`, so it could
/// leave the site. A `%` must start a valid escape.
fn is_destination_byte(bytes: &[u8], index: usize, in_path: bool) -> bool {
    match bytes[index] {
        b'%' => is_escape_at(bytes, index),
        b'"' | b'<' | b'>' => false,
        b'\\' => !in_path,
        byte => byte.is_ascii_graphic(),
    }
}

fn is_escape_at(bytes: &[u8], index: usize) -> bool {
    bytes.get(index) == Some(&b'%')
        && bytes.get(index + 1).is_some_and(u8::is_ascii_hexdigit)
        && bytes.get(index + 2).is_some_and(u8::is_ascii_hexdigit)
}

/// `.` and `..`, including the percent-encoded spellings browsers resolve.
fn is_dot_segment(segment: &str) -> bool {
    let decoded = segment.to_ascii_lowercase().replace("%2e", ".");
    decoded == "." || decoded == ".."
}

/// The route prefix under which std/auth serves its own pages.
fn auth_prefix(config: Option<&AuthConfig>) -> String {
    config
        .map(super::routes::auth_route_prefix)
        .unwrap_or_else(|| "/auth".to_string())
}

/// `value` if std/auth may redirect there after sign-in, otherwise None.
///
/// Accepts a local absolute path with an optional query and fragment, at
/// most [`MAX_RETURN_TO_BYTES`], unchanged: std/auth never rewrites a
/// destination. Rejects anything that can leave the site (`//host`,
/// `/\host`, schemes), the characters [`is_destination_byte`] refuses,
/// empty and dot path segments, and paths under the auth route prefix, where
/// std/auth's sign-in routes live: returning there would start signing in
/// again.
pub(super) fn safe_return_to(value: &str, config: Option<&AuthConfig>) -> Option<String> {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_RETURN_TO_BYTES {
        return None;
    }
    if bytes[0] != b'/' || matches!(bytes.get(1), Some(b'/' | b'\\')) {
        return None;
    }
    let path_end = value.find(['?', '#']).unwrap_or(value.len());
    if !(0..bytes.len()).all(|index| is_destination_byte(bytes, index, index < path_end)) {
        return None;
    }
    if value
        .split_once('#')
        .is_some_and(|(_, fragment)| fragment.contains('#'))
    {
        return None;
    }
    let path = &value[..path_end];
    if path.contains("//") || path.split('/').any(is_dot_segment) {
        return None;
    }
    let prefix = auth_prefix(config);
    if path == prefix || path.starts_with(&format!("{prefix}/")) {
        return None;
    }
    Some(value.to_string())
}

/// The page a GET or HEAD request asked for, as a destination: its path and
/// query exactly as sent, trailing slash, repeated and encoded parameters
/// included. None for other methods, so signing in never repeats a form
/// submission or other write, and for a target [`safe_return_to`] rejects,
/// such as a path the router matched only after removing repeated slashes.
pub(super) fn request_return_to(request: &Value, config: Option<&AuthConfig>) -> Option<String> {
    let Value::Map(map) = request else {
        return None;
    };
    let method = match map.get("method") {
        Some(Value::String(method)) => method.to_ascii_uppercase(),
        _ => return None,
    };
    if method != "GET" && method != "HEAD" {
        return None;
    }
    safe_return_to(&raw_request_target(map)?, config)
}

/// A request's target as the client sent it: `path`, then `?` and `query`
/// when the query is not empty. `query` never holds the `?` delimiter, so a
/// query that starts with `?` keeps it. None when either is not a string,
/// as in a request map std/auth did not receive from the server.
fn raw_request_target(request: &HashMap<String, Value>) -> Option<String> {
    let Some(Value::String(path)) = request.get("path") else {
        return None;
    };
    match request.get("query") {
        None | Some(Value::Unit) => Some(path.clone()),
        Some(Value::String(query)) if query.is_empty() => Some(path.clone()),
        Some(Value::String(query)) => Some(format!("{path}?{query}")),
        Some(_) => None,
    }
}

/// The `return_to` query parameter of a request, unchecked.
pub(super) fn return_to_param(request: &Value) -> Option<String> {
    let Value::Map(map) = request else {
        return None;
    };
    match map.get("query_params") {
        Some(Value::Map(params)) => match params.get(RETURN_TO_PARAM) {
            Some(Value::String(value)) => Some(value.clone()),
            _ => None,
        },
        _ => None,
    }
}

/// `destination` as a query value: everything except unreserved characters
/// and `/` is percent-encoded, so `?`, `&`, `#`, `+` and `%` survive intact.
pub(super) fn encode_return_to(destination: &str) -> String {
    let mut encoded = String::with_capacity(destination.len());
    for byte in destination.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// Whether `path` is a local route an app can send a visitor to for signing
/// in: absolute, on this site, with no fragment to absorb `return_to`.
pub(super) fn is_local_sign_in_path(path: &str) -> bool {
    path.starts_with('/')
        && !path.starts_with("//")
        && !path
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace() || ch == '\\' || ch == '#')
}

/// A destination argument, unchecked: a string or an optional string, such
/// as a missing query parameter or `safe_return_to`'s result. `expected`
/// names the accepted types.
pub(super) fn destination_arg(
    function: &str,
    expected: &str,
    value: &Value,
) -> Result<Option<String>> {
    match value {
        Value::String(value) => Ok(Some(value.clone())),
        Value::Unit => Ok(None),
        Value::EnumValue {
            enum_name,
            variant,
            values,
        } if enum_name == "Option" => match (variant.as_str(), values.as_slice()) {
            ("None", _) => Ok(None),
            ("Some", [Value::String(value)]) => Ok(Some(value.clone())),
            _ => Err(IntentError::type_error(format!(
                "[auth] {function}() destination must be {expected}, got Option of {}",
                values.first().map_or("nothing", Value::type_name)
            ))),
        },
        other => Err(IntentError::type_error(format!(
            "[auth] {function}() destination must be {expected}, got {}",
            other.type_name()
        ))),
    }
}

/// `url` with `destination` appended as its `return_to` parameter.
pub(super) fn with_return_to(url: &str, destination: Option<&str>) -> String {
    match destination {
        Some(destination) => format!(
            "{url}{}{RETURN_TO_PARAM}={}",
            if url.contains('?') { '&' } else { '?' },
            encode_return_to(destination)
        ),
        None => url.to_string(),
    }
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

/// Signature that binds `destination` to one OAuth exchange token.
pub(super) fn exchange_return_tag(secret: &str, exchange_token: &str, destination: &str) -> String {
    hex::encode(
        exchange_return_mac(secret, exchange_token, destination)
            .finalize()
            .into_bytes(),
    )
}

/// Whether `tag` is [`exchange_return_tag`] for this token and destination.
pub(super) fn verify_exchange_return_tag(
    secret: &str,
    exchange_token: &str,
    destination: &str,
    tag: &str,
) -> bool {
    hex::decode(tag).is_ok_and(|tag| {
        exchange_return_mac(secret, exchange_token, destination)
            .verify_slice(&tag)
            .is_ok()
    })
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

    fn request(method: &str, path: &str, query: &str) -> Value {
        Value::Map(HashMap::from([
            ("method".to_string(), Value::String(method.to_string())),
            ("path".to_string(), Value::String(path.to_string())),
            ("query".to_string(), Value::String(query.to_string())),
        ]))
    }

    #[test]
    fn request_destination_is_the_page_exactly_as_requested() {
        let cases = [
            (
                "GET",
                "/reports/42",
                "view=history",
                Some("/reports/42?view=history"),
            ),
            ("HEAD", "/reports/42", "", Some("/reports/42")),
            (
                "get",
                "/reports/42/",
                "a=1&a=2&b=%2F",
                Some("/reports/42/?a=1&a=2&b=%2F"),
            ),
            // The query never holds its `?`: `/reports/42??view=history`.
            (
                "GET",
                "/reports/42",
                "?view=history",
                Some("/reports/42??view=history"),
            ),
            ("GET", "/", "", Some("/")),
            (
                "GET",
                "/files/a|b^c",
                "q={x}&r=`t`&s=C:\\Users",
                Some("/files/a|b^c?q={x}&r=`t`&s=C:\\Users"),
            ),
            // A target std/auth would have to rewrite is not carried.
            ("GET", "//reports///42/", "a=1", None),
            ("GET", "/x", "p=100%", None),
            ("GET", "/x", "q=<b>", None),
            ("GET", "/x\\y", "", None),
            ("POST", "/reports/42", "view=history", None),
            ("PUT", "/reports/42", "", None),
            ("DELETE", "/reports/42", "", None),
            ("GET", "/auth/github", "", None),
            ("GET", "/a/../b", "", None),
        ];
        for (method, path, query, expected) in cases {
            assert_eq!(
                request_return_to(&request(method, path, query), None).as_deref(),
                expected,
                "{method} {path}?{query}"
            );
        }
        // A request map whose query is not the server's raw string has no
        // destination rather than a rebuilt one.
        let mut built = request("GET", "/reports/42", "");
        if let Value::Map(map) = &mut built {
            map.insert(
                "query".to_string(),
                Value::Map(HashMap::from([(
                    "view".to_string(),
                    Value::String("history".to_string()),
                )])),
            );
        }
        assert_eq!(request_return_to(&built, None), None);
    }

    #[test]
    fn query_value_encoding_round_trips_through_the_request_parser() {
        let destination = "/search?q=a%20b+c&tag=x&tag=y#top";
        let url = with_return_to("/auth/github", Some(destination));
        assert_eq!(
            url,
            "/auth/github?return_to=/search%3Fq%3Da%2520b%2Bc%26tag%3Dx%26tag%3Dy%23top"
        );
        // The server's query parser splits on `&` and decodes each value.
        let (_, value) = url.split_once("return_to=").unwrap();
        assert!(!value.contains('&') && !value.contains('#'));
        assert_eq!(urlencoding::decode(value).unwrap(), destination);
        assert_eq!(
            with_return_to("/login?tab=email", Some("/x")),
            "/login?tab=email&return_to=/x"
        );
        assert_eq!(with_return_to("/login", None), "/login");
    }

    #[test]
    fn exchange_tag_binds_destination_to_one_token_and_secret() {
        let tag = exchange_return_tag("secret", "token-a", "/reports/1");
        assert!(verify_exchange_return_tag(
            "secret",
            "token-a",
            "/reports/1",
            &tag
        ));
        assert!(!verify_exchange_return_tag(
            "secret",
            "token-a",
            "/reports/2",
            &tag
        ));
        assert!(!verify_exchange_return_tag(
            "secret",
            "token-b",
            "/reports/1",
            &tag
        ));
        assert!(!verify_exchange_return_tag(
            "other",
            "token-a",
            "/reports/1",
            &tag
        ));
        assert!(!verify_exchange_return_tag(
            "secret",
            "token-a",
            "/reports/1",
            "zz"
        ));
        assert!(!verify_exchange_return_tag(
            "secret",
            "token-a",
            "/reports/1",
            ""
        ));
    }
}
