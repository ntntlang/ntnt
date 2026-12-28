use super::cookies::{build_cleared_session_cookie, build_signed_session_cookie};
use super::guards::{encode_url_path_segment, escape_html, request_target};
use super::providers::{available_providers, suggest_provider};
use super::request_helpers::{request_device_name, request_ip_hash, request_user_agent_hash};
use super::return_to::{
    exchange_destination, exchange_url, local_sign_in_path, safe_return_to, with_return_to,
};
use super::utils::set_response_header;
use super::*;

pub(super) fn request_param<'a>(req: &'a Value, group: &str, name: &str) -> Option<&'a str> {
    let Value::Map(req) = req else { return None };
    let Value::Map(params) = req.get(group)? else {
        return None;
    };
    let Value::String(value) = params.get(name)? else {
        return None;
    };
    Some(value)
}

fn requested_destination(config: &AuthConfig, req: &Value) -> Option<String> {
    if !config.return_to_requested_url {
        return None;
    }
    safe_return_to(
        request_param(req, "query_params", "return_to")?,
        Some(config),
    )
}

fn normalize_auth_route_prefix(prefix: &str) -> std::result::Result<String, String> {
    let trimmed = prefix.trim();
    if trimmed.is_empty() {
        return Err("[auth] route_prefix must not be empty".to_string());
    }

    // The router's canonical form, which the auth guard compares against.
    let normalized = crate::stdlib::http_server::canonical_route_path(trimmed);

    if normalized == "/" {
        return Err(
            "[auth] route_prefix must include at least one non-root path segment".to_string(),
        );
    }

    if normalized.chars().any(|ch| {
        ch.is_control()
            || ch.is_whitespace()
            || !matches!(ch,
                '/' | '-'
                    | '_'
                    | '~'
                    | '.'
                    | '0'..='9'
                    | 'A'..='Z'
                    | 'a'..='z'
            )
    }) {
        return Err(
            "[auth] route_prefix contains invalid characters; use URL-safe path segments only"
                .to_string(),
        );
    }

    Ok(normalized)
}

pub(super) fn normalize_auth_route_prefix_option(
    prefix: &str,
) -> std::result::Result<String, String> {
    normalize_auth_route_prefix(prefix)
}

pub(super) fn auth_route_prefix(config: &AuthConfig) -> String {
    normalize_auth_route_prefix(&config.route_prefix).unwrap_or_else(|_| "/auth".to_string())
}

pub(super) fn auth_route_path(config: &AuthConfig, suffix: &str) -> String {
    let prefix = auth_route_prefix(config);
    let trimmed = suffix.trim_start_matches('/');
    if trimmed.is_empty() {
        prefix
    } else {
        format!("{}/{}", prefix, trimmed)
    }
}

/// A built-in auth route registered by the HTTP server.
pub struct AuthServerRoute {
    pub method: &'static str,
    pub path: String,
    pub name: &'static str,
    pub handler: fn(&[Value]) -> Result<Value>,
}

/// The single source of truth for built-in auth routes under `route_prefix`.
/// Ordered so fixed routes register before `{provider}`: routes match in
/// registration order, and `{prefix}/health` must not be read as a provider.
pub fn auth_server_routes(config: &AuthConfig) -> Vec<AuthServerRoute> {
    let route = |method, suffix: &str, name, handler| AuthServerRoute {
        method,
        path: auth_route_path(config, suffix),
        name,
        handler,
    };
    let mut routes = vec![
        route(
            "GET",
            "",
            "_auth_index",
            handle_auth_index as fn(&[Value]) -> Result<Value>,
        ),
        route("GET", "health", "_auth_health", handle_auth_health),
        route("POST", "logout", "_auth_logout", handle_auth_logout),
        route("GET", "{provider}", "_auth_start", handle_auth_start),
        route(
            "GET",
            "{provider}/callback",
            "_auth_callback",
            handle_auth_callback,
        ),
    ];
    // A configured provider wins over a fixed GET route of the same name, so
    // `{prefix}/{name}` still starts that provider's OAuth flow.
    routes.retain(|route| !shadows_provider(config, route));
    routes
}

/// std/auth's own handlers that serve visitors without a session: the
/// built-in routes above and the convenience handlers an app can mount itself
/// (`get("/auth/{provider}", auth_start)`). `auth_me` answers an anonymous
/// caller with its own 401. Under the route prefix, the auth guard exempts a
/// request only when the router selected one of these.
pub(super) const PUBLIC_AUTH_HANDLERS: [&str; 10] = [
    "_auth_index",
    "_auth_health",
    "_auth_logout",
    "_auth_start",
    "_auth_callback",
    "auth_start",
    "auth_callback",
    "auth_logout",
    "auth_health",
    "auth_me",
];

/// True when a fixed one-segment GET route would hide a configured provider.
fn shadows_provider(config: &AuthConfig, route: &AuthServerRoute) -> bool {
    let prefix = auth_route_prefix(config);
    let Some(name) = route.path.strip_prefix(&format!("{prefix}/")) else {
        return false;
    };
    route.method == "GET"
        && !name.contains('/')
        && !name.starts_with('{')
        && config
            .providers
            .iter()
            .any(|provider| provider.name == name)
}

pub(super) fn auth_route_manifest(config: &AuthConfig) -> Vec<String> {
    auth_server_routes(config)
        .into_iter()
        .map(|route| route.path)
        .collect()
}

pub(super) fn auth_route_collision_warnings(config: &AuthConfig) -> Vec<String> {
    let mut warnings = Vec::new();
    let prefix = auth_route_prefix(config);

    if config
        .providers
        .iter()
        .any(|provider| provider.name == "health")
    {
        warnings.push(format!(
            "Provider 'health' uses {}; the built-in auth health route is not registered.",
            auth_route_path(config, "health")
        ));
    }

    for protected in get_protected_paths() {
        let normalized = protected.trim();
        if normalized == "/*" || normalized == "/" {
            warnings.push(format!(
                "Protected path '{}' overlaps built-in auth routes under '{}'; auth routes remain exempt, but this catch-all may surprise app authors.",
                protected, prefix
            ));
            continue;
        }

        if let Some(base) = normalized.strip_suffix("/*") {
            let base = base.trim_end_matches('/');
            if prefix == base || prefix.starts_with(&format!("{}/", base)) {
                warnings.push(format!(
                    "Protected path '{}' overlaps built-in auth route prefix '{}'; auth routes stay exempt, but review middleware order and custom route wiring.",
                    protected, prefix
                ));
            }
        } else {
            let static_routes = [
                auth_route_path(config, ""),
                auth_route_path(config, "logout"),
                auth_route_path(config, "health"),
            ];
            if static_routes.iter().any(|route| route == normalized) {
                warnings.push(format!(
                    "Protected path '{}' exactly matches a built-in static auth route; auth routes stay exempt, but this pattern is likely accidental.",
                    protected
                ));
            }
        }
    }

    warnings
}

fn store_unavailable() -> Value {
    let mut response = json_response(
        Value::Map(HashMap::from([(
            "error".into(),
            Value::String("auth_store_unavailable".into()),
        )])),
        503,
    );
    set_response_header(&mut response, "Cache-Control", "no-store");
    response
}

pub fn handle_auth_start(args: &[Value]) -> Result<Value> {
    let req = &args[0];

    let provider_name = request_param(req, "params", "provider").ok_or_else(|| {
        IntentError::runtime_error("[auth] No provider specified in /auth/{provider}".to_string())
    })?;

    let config = get_auth_config().ok_or_else(|| {
        IntentError::runtime_error(
            "[auth] Auth not configured - call enable_auth() first".to_string(),
        )
    })?;

    // An unknown provider segment is a missing page, not a server error:
    // GET {prefix}/logout or a typo must not surface as a 500.
    let Some(provider) = config
        .providers
        .iter()
        .find(|provider| provider.name == provider_name)
    else {
        let msg = if let Some(suggestion) = suggest_provider(provider_name) {
            format!(
                "[auth] Unknown provider \"{}\"\n       Did you mean \"{}\"?\n       Available providers: {}",
                provider_name,
                suggestion,
                available_providers()
            )
        } else {
            format!(
                "[auth] Unknown provider \"{}\"\n       Available providers: {}",
                provider_name,
                available_providers()
            )
        };
        eprintln!("{}", msg);
        return Ok(json_response(
            Value::Map(HashMap::from([(
                "error".to_string(),
                Value::String("unknown_auth_provider".to_string()),
            )])),
            404,
        ));
    };

    if let Some(redirect) = browser_binding::go_to_site(req, &config, &provider.name) {
        return Ok(redirect);
    }

    let (state, browser_cookie) = browser_binding::bind(&generate_oauth_state(), req, &config)
        .map_err(IntentError::runtime_error)?;
    let nonce = if provider.supports_oidc {
        Some(generate_nonce())
    } else {
        None
    };

    let (pkce_verifier, pkce_challenge) = if provider.use_pkce {
        let verifier = generate_pkce_verifier();
        let challenge = generate_pkce_challenge(&verifier);
        (Some(verifier), Some(challenge))
    } else {
        (None, None)
    };

    let (host, proto) = get_host_and_proto(req);
    let redirect_uri = format!(
        "{}://{}{}",
        proto,
        host,
        auth_route_path(&config, &format!("{}/callback", provider.name))
    );

    // Keep this attempt's destination off the provider URL, alongside PKCE.
    if storage::persist_oauth_state(OAuthState {
        state: state.clone(),
        provider: provider.name.clone(),
        redirect_url: redirect_uri.clone(),
        nonce: nonce.clone(),
        pkce_verifier,
        remember_me: false,
        device_name: request_device_name(req),
        user_agent_hash: request_user_agent_hash(req),
        last_ip_hash: request_ip_hash(req),
        return_to: requested_destination(&config, req),
        created_at: chrono::Utc::now().timestamp(),
    })
    .is_err()
    {
        return Ok(store_unavailable());
    }

    let mut provider_for_url = provider.clone();
    if config.store_tokens
        && !provider_for_url.extra_params.contains_key("access_type")
        && provider_for_url.authorize_url.contains("google")
    {
        provider_for_url
            .extra_params
            .insert("access_type".to_string(), "offline".to_string());
        if !provider_for_url.extra_params.contains_key("prompt") {
            provider_for_url
                .extra_params
                .insert("prompt".to_string(), "consent".to_string());
        }
    }

    let auth_url = generate_auth_url(
        &provider_for_url,
        &redirect_uri,
        &state,
        nonce.as_deref(),
        pkce_challenge.as_deref(),
    );

    let mut response = redirect_response(&auth_url, Some(&browser_cookie));
    if config.return_to_requested_url {
        // The page that linked here can name a destination in its URL. Keep
        // that URL out of the Referer the provider receives, whatever policy
        // the app set for its own pages.
        set_response_header(&mut response, "Referrer-Policy", "no-referrer");
    }
    Ok(response)
}

pub fn handle_auth_protect(args: &[Value]) -> Result<Value> {
    match enforce_auth_for_request(&args[0], false) {
        Ok(Some(cookie)) => {
            let mut response = match redirect_response(&request_target(&args[0]), Some(&cookie)) {
                Value::Map(map) => map,
                other => return Ok(other),
            };
            response.insert("status".to_string(), Value::Int(307));
            Ok(Value::Map(response))
        }
        Ok(None) => Ok(Value::Unit),
        Err(response) => Ok(*response),
    }
}

pub fn handle_auth_index(args: &[Value]) -> Result<Value> {
    let config = get_auth_config()
        .ok_or_else(|| IntentError::runtime_error("[auth] Auth not configured".to_string()))?;

    if !config.login_page_enabled {
        return Ok(json_response(
            Value::Map(HashMap::from([
                (
                    "error".to_string(),
                    Value::String(
                        "Built-in auth login page is disabled. Mount a custom route or enable login_page.".to_string(),
                    ),
                ),
                (
                    "routes".to_string(),
                    Value::Array(
                        auth_route_manifest(&config)
                            .into_iter()
                            .map(Value::String)
                            .collect(),
                    ),
                ),
            ])),
            404,
        ));
    }

    let destination = args
        .first()
        .and_then(|req| requested_destination(&config, req));
    let provider_url = |provider: &ProviderConfig| {
        let path = auth_route_path(&config, &encode_url_path_segment(&provider.name));
        with_return_to(&path, destination.as_deref())
    };
    if let [provider] = config.providers.as_slice() {
        return Ok(redirect_response(&provider_url(provider), None));
    }

    let provider_links = config
        .providers
        .iter()
        .map(|provider| {
            let label = escape_html(&provider.name);
            format!(
                r#"<li><a class="ntnt-auth-provider" href="{href}">Sign in with {label}</a></li>"#,
                href = escape_html(&provider_url(provider)),
                label = label
            )
        })
        .collect::<Vec<_>>()
        .join("\n");

    let title = escape_html(&config.login_page_title);
    let heading = escape_html(&config.login_page_heading);
    let copy = escape_html(&config.login_page_copy);
    let logo_html = config
        .login_page_logo_url
        .as_ref()
        .map(|logo| logo.trim())
        .filter(|logo| !logo.is_empty())
        .map(|logo| {
            format!(
                r#"<img class="ntnt-auth-logo" src="{}" alt="{} logo">"#,
                escape_html(logo),
                title
            )
        })
        .unwrap_or_default();

    let mut page = html_response(&format!(
        r#"<!doctype html>
<html>
  <head>
    <meta charset="utf-8">
    <meta name="viewport" content="width=device-width, initial-scale=1">
    <title>{title}</title>
    <style>
      :root {{ color-scheme: light dark; }}
      body {{ font-family: system-ui, sans-serif; margin: 0; background: #0b1020; color: #f5f7fb; }}
      main {{ max-width: 28rem; margin: 4rem auto; padding: 2rem; background: rgba(15, 23, 42, 0.92); border-radius: 1rem; box-shadow: 0 20px 40px rgba(0,0,0,0.25); }}
      h1 {{ margin-bottom: 0.5rem; }}
      p {{ color: #cbd5e1; line-height: 1.5; }}
      ul {{ list-style: none; padding: 0; margin: 1.5rem 0 0; display: grid; gap: 0.75rem; }}
      a.ntnt-auth-provider {{ display: block; padding: 0.85rem 1rem; border-radius: 0.75rem; text-decoration: none; background: #2563eb; color: white; font-weight: 600; text-align: center; }}
      .ntnt-auth-logo {{ max-width: 72px; max-height: 72px; display: block; margin-bottom: 1rem; border-radius: 0.75rem; }}
    </style>
  </head>
  <body>
    <main>
      {logo_html}
      <h1>{heading}</h1>
      <p>{copy}</p>
      <ul>
        {provider_links}
      </ul>
    </main>
  </body>
</html>"#,
        title = title,
        heading = heading,
        copy = copy,
        logo_html = logo_html,
        provider_links = provider_links,
    ));
    if destination.is_some() {
        // This page's URL names the destination: send it to no other site.
        set_response_header(&mut page, "Referrer-Policy", "same-origin");
    }
    Ok(page)
}

/// Send a failed sign-in to `failure_url` with the page it was for, so that
/// the next attempt can still end there. A page on another site is not told.
fn sign_in_failed(config: &AuthConfig, page: Option<&str>) -> Value {
    let page = page
        .filter(|_| config.return_to_requested_url && local_sign_in_path(&config.failure_url))
        .and_then(|page| safe_return_to(page, Some(config)));
    redirect_response(&with_return_to(&config.failure_url, page.as_deref()), None)
}

pub fn handle_auth_callback(args: &[Value]) -> Result<Value> {
    let req = &args[0];

    let config = get_auth_config()
        .ok_or_else(|| IntentError::runtime_error("[auth] Auth not configured".to_string()))?;

    let query = |name: &str| request_param(req, "query_params", name);
    let code = query("code");
    if let Some(err) = query("error") {
        eprintln!("[auth] OAuth error: {err:?}");
        // A refused attempt is over. Use up its state, but keep the page the
        // visitor asked for. Without the store, they lose only that page.
        let attempt = query("state")
            .and_then(|state| storage::try_consume_oauth_state(state).ok())
            .flatten();
        let page = attempt.and_then(|attempt| attempt.return_to);
        return Ok(sign_in_failed(&config, page.as_deref()));
    }

    if let Some(exchange_token) = query("exchange") {
        if !browser_binding::is_bound(exchange_token, req, &config) {
            return Ok(redirect_response(&config.failure_url, None));
        }
        let exchanged = match consume_exchange_token(exchange_token) {
            Ok(value) => value,
            Err(_) => return Ok(store_unavailable()),
        };
        if code.is_some() {
            eprintln!(
                "[auth] Ignoring exchange token — OAuth code also present (crafted request?)"
            );
        } else if let Some(session_id) = exchanged {
            let Ok((session, _)) = sessions::try_session_for_request(&session_id) else {
                return Ok(store_unavailable());
            };
            if session.is_some() {
                let cookie = build_signed_session_cookie(&config, &session_id, None)
                    .map_err(IntentError::runtime_error)?;

                let destination = exchange_destination(
                    &config,
                    exchange_token,
                    query("return_to"),
                    query("return_sig"),
                )
                .unwrap_or_else(|| config.success_url.clone());
                return Ok(redirect_response(&destination, Some(&cookie)));
            } else {
                eprintln!("[auth] Exchange token valid but session not found");
                return Ok(redirect_response(&config.failure_url, None));
            }
        } else {
            eprintln!("[auth] Invalid or expired exchange token");
            return Ok(redirect_response(&config.failure_url, None));
        }
    }

    if query("state").is_some_and(|state| !browser_binding::is_bound(state, req, &config)) {
        return Ok(redirect_response(&config.failure_url, None));
    }
    let state = match query("state")
        .map(storage::try_consume_oauth_state)
        .transpose()
    {
        Ok(state) => state.flatten(),
        Err(_) => return Ok(store_unavailable()),
    };
    let (Some(oauth_state), Some(code)) = (state, code) else {
        eprintln!("[auth] Invalid callback - missing code or state");
        return Ok(redirect_response(&config.failure_url, None));
    };

    let failed = || sign_in_failed(&config, oauth_state.return_to.as_deref());

    let provider = config
        .providers
        .iter()
        .find(|provider| provider.name == oauth_state.provider);
    if provider.is_none() {
        eprintln!("[auth] Provider not found: {}", oauth_state.provider);
        return Ok(failed());
    }
    let provider = provider.unwrap();
    let provider_name = provider.name.clone();

    let tokens = match exchange_code_for_tokens(
        provider,
        code,
        &oauth_state.redirect_url,
        oauth_state.pkce_verifier.as_deref(),
    ) {
        Ok(tokens) => tokens,
        Err(error) => {
            eprintln!("{}", error);
            return Ok(failed());
        }
    };

    let user_info = if let Some(id_token) = &tokens.id_token {
        match decode_id_token(id_token) {
            Ok(claims) => {
                if let Err(error) = validate_id_token_claims(
                    &claims,
                    provider.issuer.as_deref(),
                    &provider.client_id,
                    oauth_state.nonce.as_deref(),
                ) {
                    eprintln!("{}", error);
                    return Ok(failed());
                }
                claims
            }
            Err(error) => {
                eprintln!(
                    "[auth] ID token decode failed, falling back to userinfo: {}",
                    error
                );
                match fetch_userinfo(provider, &tokens.access_token) {
                    Ok(user_info) => user_info,
                    Err(error) => {
                        eprintln!("{}", error);
                        return Ok(failed());
                    }
                }
            }
        }
    } else {
        match fetch_userinfo(provider, &tokens.access_token) {
            Ok(user_info) => user_info,
            Err(error) => {
                eprintln!("{}", error);
                return Ok(failed());
            }
        }
    };

    let effective_session_ttl = config
        .session_ttl
        .min(config.max_session_ttl.unwrap_or(config.session_ttl));
    let session = create_session(
        &provider_name,
        user_info,
        if config.store_tokens {
            Some(&tokens)
        } else {
            None
        },
        effective_session_ttl,
    )
    .map_err(|error| {
        IntentError::runtime_error(format!("[auth] Failed to create session: {}", error))
    })?;
    let mut session = session;
    session.device_name = oauth_state.device_name.clone();
    session.user_agent_hash = oauth_state.user_agent_hash.clone();
    session.last_ip_hash = oauth_state.last_ip_hash.clone();
    let session_id = session.id.clone();
    match sessions::persist_for_request(req, session, true) {
        Ok(()) => {}
        Err(storage::SessionWriteError::Unavailable) => return Ok(store_unavailable()),
        Err(storage::SessionWriteError::Rotation(reason)) => {
            return Err(IntentError::runtime_error(format!(
                "[auth] Failed to rotate session after OAuth callback: {reason}"
            )));
        }
    }

    let (exchange_token, browser_cookie) =
        browser_binding::bind(&generate_session_id(), req, &config)
            .map_err(IntentError::runtime_error)?;
    if store_exchange_token(&exchange_token, &session_id).is_err() {
        return Ok(store_unavailable());
    }

    let safe_provider = encode_url_path_segment(&provider_name);
    let callback_url = exchange_url(
        &config,
        &auth_route_path(&config, &format!("{}/callback", safe_provider)),
        &exchange_token,
        oauth_state.return_to.as_deref(),
    );
    // The URL holds only URL-safe characters; escape `&` for the attributes.
    let html = format!(
        r#"<!DOCTYPE html>
<html><head><meta charset="utf-8"><title>Completing login...</title>
<meta http-equiv="refresh" content="0;url={attribute_url}"></head>
<body><p>Completing login...</p>
<script>window.location.replace("{url}");</script>
<noscript><a href="{attribute_url}">Click here to continue</a></noscript>
</body></html>"#,
        url = callback_url,
        attribute_url = escape_html(&callback_url)
    );

    add_set_cookie_header(&html_response(&html), &browser_cookie)
        .map_err(IntentError::runtime_error)
}

fn auth_health_enabled(config: &AuthConfig) -> bool {
    if config.health_endpoint {
        return true;
    }

    std::env::var("NTNT_ENV")
        .map(|v| v != "production" && v != "prod")
        .unwrap_or(true)
}

fn sanitize_session_store_label(store: &SessionStore) -> String {
    match store {
        SessionStore::Memory => "memory".to_string(),
        SessionStore::Sqlite(_) => "sqlite".to_string(),
        SessionStore::Postgres(_) => "postgres".to_string(),
        SessionStore::Redis(url) => crate::stdlib::redis_tls::backend_name(url).to_string(),
    }
}

fn auth_health_warnings(config: &AuthConfig, request: Option<&Value>) -> Vec<String> {
    let mut warnings = Vec::new();
    let is_prod = std::env::var("NTNT_ENV")
        .map(|v| v == "production" || v == "prod")
        .unwrap_or(false);

    if matches!(config.session_store, SessionStore::Memory) && is_prod {
        warnings.push("Production is using in-memory session storage; sessions will be lost on restart and are not shared across instances.".to_string());
    }

    if is_prod && config.session_secret == DEFAULT_SESSION_SECRET_SENTINEL {
        warnings.push("Production is using the default session secret sentinel; auth should fail closed before this is reachable.".to_string());
    }

    if config.providers.is_empty() {
        warnings.push("No OAuth providers configured.".to_string());
    }

    let site_url_missing = std::env::var("SITE_URL").is_err();
    let callback_example = request.map(get_host_and_proto).and_then(|(host, proto)| {
        config.providers.first().map(|provider| {
            format!(
                "{}://{}{}",
                proto,
                host,
                auth_route_path(config, &format!("{}/callback", provider.name))
            )
        })
    });

    for provider in &config.providers {
        if provider.client_id.trim().is_empty() {
            warnings.push(format!(
                "Provider '{}' is missing client_id.",
                provider.name
            ));
        }
        if provider.client_secret.trim().is_empty() {
            warnings.push(format!(
                "Provider '{}' is missing client_secret.",
                provider.name
            ));
        }
    }

    if site_url_missing {
        if let Some(callback) = callback_example {
            warnings.push(format!(
                "SITE_URL is not set; OAuth callback URLs currently depend on request host headers (example callback: {}).",
                callback
            ));
        }
    }

    warnings
}

pub fn handle_auth_health(args: &[Value]) -> Result<Value> {
    let config = get_auth_config()
        .ok_or_else(|| IntentError::runtime_error("[auth] Auth not configured".to_string()))?;

    if !auth_health_enabled(&config) {
        return Ok(crate::stdlib::http_server::create_error_response(
            404,
            "Auth health endpoint is disabled in production.",
        ));
    }

    let request = args.first();
    let mut response = HashMap::new();
    response.insert("ok".to_string(), serde_json::Value::Bool(true));
    response.insert(
        "environment".to_string(),
        serde_json::Value::String(
            std::env::var("NTNT_ENV").unwrap_or_else(|_| "development".to_string()),
        ),
    );
    response.insert(
        "health_endpoint".to_string(),
        serde_json::Value::Bool(config.health_endpoint),
    );
    response.insert(
        "providers".to_string(),
        serde_json::Value::Array(
            config
                .providers
                .iter()
                .map(|provider| {
                    serde_json::json!({
                        "name": provider.name,
                        "supports_oidc": provider.supports_oidc,
                        "use_pkce": provider.use_pkce,
                        "has_client_id": !provider.client_id.trim().is_empty(),
                        "has_client_secret": !provider.client_secret.trim().is_empty(),
                        "authorize_url": provider.authorize_url,
                        "token_url": provider.token_url,
                    })
                })
                .collect(),
        ),
    );
    response.insert(
        "routes".to_string(),
        serde_json::json!({
            "prefix": auth_route_prefix(&config),
            "index": auth_route_path(&config, ""),
            "start": auth_route_path(&config, "{provider}"),
            "callback": auth_route_path(&config, "{provider}/callback"),
            "logout": auth_route_path(&config, "logout"),
            "health": auth_route_path(&config, "health"),
            "success_url": config.success_url,
            "failure_url": config.failure_url,
            "logout_url": config.logout_url,
            "return_to_requested_url": config.return_to_requested_url,
        }),
    );
    response.insert(
        "cookie".to_string(),
        serde_json::json!({
            "name": config.cookie_name,
            "secure": config.cookie_secure,
            "same_site": config.cookie_same_site,
            "http_only": true,
        }),
    );
    response.insert(
        "session".to_string(),
        serde_json::json!({
            "store": sanitize_session_store_label(&config.session_store),
            "store_tokens": config.store_tokens,
            "session_ttl": config.session_ttl,
            "refresh_ttl": config.refresh_ttl,
            "sliding_sessions": config.sliding_sessions,
            "refresh_throttle": config.refresh_throttle,
            "max_session_ttl": config.max_session_ttl,
            "preset": config.auth_preset,
        }),
    );
    response.insert(
        "route_collision_warnings".to_string(),
        serde_json::Value::Array(
            auth_route_collision_warnings(&config)
                .into_iter()
                .map(serde_json::Value::String)
                .collect(),
        ),
    );
    response.insert(
        "protected_paths".to_string(),
        serde_json::Value::Array(
            get_protected_paths()
                .into_iter()
                .map(serde_json::Value::String)
                .collect(),
        ),
    );
    if let Some(req) = request {
        let (host, proto) = get_host_and_proto(req);
        response.insert(
            "request_context".to_string(),
            serde_json::json!({
                "host": host,
                "proto": proto,
            }),
        );
    }
    response.insert(
        "warnings".to_string(),
        serde_json::Value::Array(
            auth_health_warnings(&config, request)
                .into_iter()
                .map(serde_json::Value::String)
                .collect(),
        ),
    );

    let value_map = json_map_to_value_map(&response.into_iter().collect());
    Ok(json_response(Value::Map(value_map), 200))
}

pub fn handle_auth_logout(args: &[Value]) -> Result<Value> {
    let req = &args[0];
    let config = get_auth_config().unwrap_or_default();

    if let Some(session_id) = get_session_id_from_request(req) {
        delete_session_by_id(&session_id);
    }

    let cookie = build_cleared_session_cookie(&config, None).map_err(IntentError::runtime_error)?;

    Ok(redirect_response(&config.logout_url, Some(&cookie)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_server_routes_use_prefix_and_register_fixed_routes_first() {
        let config = AuthConfig {
            route_prefix: "/account".to_string(),
            ..AuthConfig::default()
        };
        let routes = auth_server_routes(&config);
        let paths: Vec<_> = routes.iter().map(|r| (r.method, r.path.as_str())).collect();
        assert_eq!(
            paths,
            [
                ("GET", "/account"),
                ("GET", "/account/health"),
                ("POST", "/account/logout"),
                ("GET", "/account/{provider}"),
                ("GET", "/account/{provider}/callback"),
            ]
        );
        assert_eq!(
            auth_route_manifest(&config),
            routes.iter().map(|r| r.path.clone()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn route_prefix_uses_the_router_canonical_path() {
        // Repeated slashes would leave the guard comparing against a prefix
        // no canonical request path has, and make the login redirect
        // protocol-relative.
        for (prefix, canonical) in [
            ("//account", "/account"),
            ("account//", "/account"),
            ("/my//account/", "/my/account"),
        ] {
            assert_eq!(
                normalize_auth_route_prefix_option(prefix).as_deref(),
                Ok(canonical),
                "{prefix}"
            );
        }
        assert!(normalize_auth_route_prefix_option("//").is_err());
        let config = AuthConfig {
            route_prefix: "//account".to_string(),
            ..AuthConfig::default()
        };
        assert_eq!(auth_route_path(&config, ""), "/account");
    }

    #[test]
    fn public_auth_handlers_name_exactly_std_auth_handlers() {
        // Every built-in route handler is public, for any provider set.
        for providers in [vec![], vec!["github"], vec!["health", "google"]] {
            let config = AuthConfig {
                providers: providers
                    .into_iter()
                    .map(|name| ProviderConfig {
                        name: name.to_string(),
                        ..ProviderConfig::default()
                    })
                    .collect(),
                ..AuthConfig::default()
            };
            for route in auth_server_routes(&config) {
                assert!(PUBLIC_AUTH_HANDLERS.contains(&route.name), "{}", route.name);
            }
        }
        // The others are std/auth exports apps mount themselves.
        let module = super::super::init();
        for name in PUBLIC_AUTH_HANDLERS.iter().filter(|n| !n.starts_with('_')) {
            assert!(
                matches!(module.get(*name), Some(Value::NativeFunction { name: native, .. }) if native == name),
                "{name} must be a std/auth native handler"
            );
        }
    }

    #[test]
    fn provider_named_like_a_fixed_route_wins_over_it() {
        let config = AuthConfig {
            providers: vec![ProviderConfig {
                name: "health".to_string(),
                ..ProviderConfig::default()
            }],
            ..AuthConfig::default()
        };
        let paths: Vec<_> = auth_server_routes(&config)
            .into_iter()
            .map(|route| route.path)
            .collect();
        assert!(!paths.contains(&"/auth/health".to_string()), "{paths:?}");
        assert!(paths.contains(&"/auth/{provider}".to_string()));
        assert!(auth_route_collision_warnings(&config)
            .iter()
            .any(|w| w.contains("Provider 'health'")));
    }
}
