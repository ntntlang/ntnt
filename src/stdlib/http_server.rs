//! HTTP Server module for NTNT
//!
//! Provides a simple HTTP server with routing support for building web applications.
//!
//! Example usage:
//! ```ntnt
//! use "std/http/server"
//!
//! fn home(req) {
//!     return text("Hello, World!")
//! }
//!
//! fn get_user(req) {
//!     let id = req.params.id
//!     return json({ "id": id, "name": "User " + id })
//! }
//!
//! get("/", home)
//! get("/users/{id}", get_user)
//! listen(8080)
//! ```

use crate::error::{IntentError, Result};
use crate::interpreter::Value;
use crate::stdlib::json::json_to_intent_value;
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::SystemTime;

// =============================================================================
// Security Configuration
// =============================================================================

/// Security configuration loaded from environment variables
#[derive(Debug, Clone)]
pub struct SecurityConfig {
    /// Maximum request body size in bytes (default: 10MB)
    pub max_body_size: usize,
    /// Whether to add security headers to all responses (default: true)
    pub security_headers: bool,
    /// Whether running in production mode (default: false)
    pub production_mode: bool,
    /// Whether to show detailed error messages (default: true in dev, false in prod)
    pub detailed_errors: bool,
}

impl Default for SecurityConfig {
    fn default() -> Self {
        let production_mode = std::env::var("NTNT_ENV")
            .map(|v| v == "production" || v == "prod")
            .unwrap_or(false);

        SecurityConfig {
            max_body_size: std::env::var("NTNT_MAX_BODY_SIZE")
                .ok()
                .and_then(|s| parse_size(&s))
                .unwrap_or(10 * 1024 * 1024), // 10MB default
            security_headers: std::env::var("NTNT_SECURITY_HEADERS")
                .map(|v| v != "0" && v.to_lowercase() != "false")
                .unwrap_or(true), // Enabled by default
            production_mode,
            detailed_errors: std::env::var("NTNT_DETAILED_ERRORS")
                .map(|v| v == "1" || v.to_lowercase() == "true")
                .unwrap_or(!production_mode), // Detailed in dev, generic in prod
        }
    }
}

/// Parse a size string like "10MB", "1GB", "500KB" into bytes.
///
/// A size too large to count is not a size: the multiplication would wrap in
/// a release build and turn an absurd value into a small limit, or into zero.
fn parse_size(s: &str) -> Option<usize> {
    let s = s.trim().to_uppercase();
    let scaled = |num: &str, unit: usize| num.trim().parse::<usize>().ok()?.checked_mul(unit);
    if let Some(num) = s.strip_suffix("GB") {
        scaled(num, 1024 * 1024 * 1024)
    } else if let Some(num) = s.strip_suffix("MB") {
        scaled(num, 1024 * 1024)
    } else if let Some(num) = s.strip_suffix("KB") {
        scaled(num, 1024)
    } else if let Some(num) = s.strip_suffix('B') {
        num.trim().parse::<usize>().ok()
    } else {
        s.parse::<usize>().ok()
    }
}

/// Global security configuration (loaded once from environment)
static SECURITY_CONFIG: OnceLock<SecurityConfig> = OnceLock::new();

/// Get the global security configuration
pub fn get_security_config() -> &'static SecurityConfig {
    SECURITY_CONFIG.get_or_init(SecurityConfig::default)
}

/// Default security headers added to all responses.
///
/// These are sensible defaults that protect against common web vulnerabilities.
/// All headers can be overridden by the application — if the app sets a header
/// with the same name, the app's value takes precedence.
///
/// To disable all security headers: `NTNT_SECURITY_HEADERS=false`
///
/// Individual headers can be overridden in route handlers by returning them
/// in the response map's `headers` field.
pub fn get_default_security_headers() -> HashMap<String, Value> {
    let mut headers = HashMap::new();

    let is_production = std::env::var("NTNT_ENV")
        .map(|v| v == "production" || v == "prod")
        .unwrap_or(false);

    // Prevent MIME type sniffing
    headers.insert(
        "x-content-type-options".to_string(),
        Value::String("nosniff".to_string()),
    );

    // Prevent clickjacking (override with SAMEORIGIN if your app uses iframes)
    headers.insert(
        "x-frame-options".to_string(),
        Value::String("DENY".to_string()),
    );

    // Control referrer information
    headers.insert(
        "referrer-policy".to_string(),
        Value::String("strict-origin-when-cross-origin".to_string()),
    );

    // Prevent XSS in older browsers
    headers.insert(
        "x-xss-protection".to_string(),
        Value::String("1; mode=block".to_string()),
    );

    // HSTS: Force HTTPS in production (browsers remember for 1 year)
    // Disabled in dev to avoid breaking localhost HTTP
    if is_production {
        headers.insert(
            "strict-transport-security".to_string(),
            Value::String("max-age=31536000; includeSubDomains".to_string()),
        );
    }

    // Restrict browser features (camera, mic, geolocation, etc.)
    // Apps that need these can override with specific permissions
    headers.insert(
        "permissions-policy".to_string(),
        Value::String(
            "camera=(), microphone=(), geolocation=(), payment=(), usb=(), magnetometer=(), gyroscope=(), accelerometer=()"
                .to_string(),
        ),
    );

    headers
}

/// Apply security headers to a response map
pub fn apply_security_headers(response: &mut HashMap<String, Value>) {
    let config = get_security_config();

    // Get existing headers or create new map
    let headers = match response.get_mut("headers") {
        Some(Value::Map(h)) => h,
        _ => {
            response.insert("headers".to_string(), Value::Map(HashMap::new()));
            match response.get_mut("headers") {
                Some(Value::Map(h)) => h,
                _ => return,
            }
        }
    };

    if config.security_headers {
        let security_headers = get_default_security_headers();

        // Add security headers only if not already set (allow app to override)
        // Use case-insensitive comparison since HTTP headers are case-insensitive
        for (key, value) in security_headers {
            let already_set = headers.keys().any(|k| k.eq_ignore_ascii_case(&key));
            if !already_set {
                headers.insert(key, value);
            }
        }
    }

    // Cache-Control for dynamic responses (independent of security headers toggle)
    // Static files set their own Cache-Control in serve_static().
    let has_cache_control = headers
        .keys()
        .any(|k| k.eq_ignore_ascii_case("cache-control"));
    if !has_cache_control {
        headers.insert(
            "cache-control".to_string(),
            Value::String("no-store".to_string()),
        );
    }
}

/// Represents a route segment - either static text or a parameter
#[derive(Debug, Clone)]
pub enum RouteSegment {
    Static(String),
    Param {
        name: String,
        /// Type constraint: "Int", "Float", or None (defaults to String)
        param_type: Option<String>,
    },
}

/// A compiled route with its pattern parsed into segments
#[derive(Debug, Clone)]
pub struct Route {
    pub method: String,
    pub pattern: String,
    pub segments: Vec<RouteSegment>,
}

/// Information about a route's source file for hot-reload
#[derive(Debug, Clone)]
pub struct RouteSource {
    pub file_path: Option<String>, // None for inline routes
    pub mtime: Option<SystemTime>, // Last modification time
    pub imported_files: HashMap<String, SystemTime>, // Tracked imports for this route
}

/// Content-Security-Policy configuration
#[derive(Debug, Clone)]
pub struct CspConfig {
    pub directives: HashMap<String, String>,
    pub report_only: bool,
}

impl Default for CspConfig {
    fn default() -> Self {
        let mut directives = HashMap::new();
        directives.insert("default-src".to_string(), "'self'".to_string());
        directives.insert("script-src".to_string(), "'self'".to_string());
        directives.insert(
            "style-src".to_string(),
            "'self' 'unsafe-inline'".to_string(),
        );
        directives.insert("img-src".to_string(), "'self' data: https:".to_string());
        directives.insert("font-src".to_string(), "'self'".to_string());
        directives.insert("connect-src".to_string(), "'self'".to_string());
        directives.insert("frame-ancestors".to_string(), "'none'".to_string());
        directives.insert("base-uri".to_string(), "'self'".to_string());
        directives.insert("form-action".to_string(), "'self'".to_string());
        CspConfig {
            directives,
            report_only: false,
        }
    }
}

impl CspConfig {
    /// Create CSP config from an options map
    pub fn from_value(options: &HashMap<String, Value>) -> Self {
        let mut config = CspConfig::default();

        // Parse report_only flag
        if let Some(Value::Bool(ro)) = options.get("report_only") {
            config.report_only = *ro;
        }

        // All other string keys are CSP directives
        for (key, value) in options {
            if key == "report_only" {
                continue;
            }
            if let Value::String(s) = value {
                config.directives.insert(key.clone(), s.clone());
            }
        }

        config
    }

    /// Build the CSP header value string
    pub fn to_header_value(&self) -> String {
        let mut parts: Vec<String> = self
            .directives
            .iter()
            .map(|(k, v)| format!("{} {}", k, v))
            .collect();
        parts.sort(); // deterministic output
        parts.join("; ")
    }

    /// Get the header name (report-only or enforcing)
    pub fn header_name(&self) -> &'static str {
        if self.report_only {
            "content-security-policy-report-only"
        } else {
            "content-security-policy"
        }
    }

    /// Apply CSP header to a response map (sync path)
    pub fn apply_to_response(&self, response: &mut HashMap<String, Value>) {
        // Create headers map if missing (mirrors apply_security_headers behavior)
        if !response.contains_key("headers") {
            response.insert("headers".to_string(), Value::Map(HashMap::new()));
        }
        let headers = match response.get_mut("headers") {
            Some(Value::Map(h)) => h,
            _ => return,
        };
        let key = self.header_name().to_string();
        let already_set = headers.keys().any(|k| k.eq_ignore_ascii_case(&key));
        if !already_set {
            headers.insert(key, Value::String(self.to_header_value()));
        }
    }
}

/// CORS (Cross-Origin Resource Sharing) configuration
#[derive(Debug, Clone)]
pub struct CorsConfig {
    pub origins: Vec<String>, // Allowed origins (["*"] for wildcard)
    pub methods: Vec<String>, // Allowed HTTP methods
    pub headers: Vec<String>, // Allowed request headers
    pub credentials: bool,    // Whether to allow credentials
    pub max_age: i64,         // Preflight cache duration in seconds
}

impl Default for CorsConfig {
    fn default() -> Self {
        CorsConfig {
            origins: vec!["*".to_string()],
            methods: vec![
                "GET".to_string(),
                "POST".to_string(),
                "PUT".to_string(),
                "DELETE".to_string(),
                "PATCH".to_string(),
                "OPTIONS".to_string(),
            ],
            headers: vec![
                "Content-Type".to_string(),
                "Authorization".to_string(),
                "Accept".to_string(),
            ],
            credentials: false,
            max_age: 86400,
        }
    }
}

impl CorsConfig {
    /// Create CORS config from an options map
    pub fn from_value(options: &HashMap<String, Value>) -> Self {
        let mut config = CorsConfig::default();

        // Parse origins
        if let Some(origins) = options.get("origins") {
            match origins {
                Value::String(s) => {
                    config.origins = vec![s.clone()];
                }
                Value::Array(arr) => {
                    config.origins = arr
                        .iter()
                        .filter_map(|v| {
                            if let Value::String(s) = v {
                                Some(s.clone())
                            } else {
                                None
                            }
                        })
                        .collect();
                }
                _ => {}
            }
        }

        // Parse methods
        if let Some(Value::Array(methods)) = options.get("methods") {
            config.methods = methods
                .iter()
                .filter_map(|v| {
                    if let Value::String(s) = v {
                        Some(s.to_uppercase())
                    } else {
                        None
                    }
                })
                .collect();
        }

        // Parse headers
        if let Some(Value::Array(headers)) = options.get("headers") {
            config.headers = headers
                .iter()
                .filter_map(|v| {
                    if let Value::String(s) = v {
                        Some(s.clone())
                    } else {
                        None
                    }
                })
                .collect();
        }

        // Parse credentials
        if let Some(Value::Bool(creds)) = options.get("credentials") {
            config.credentials = *creds;
        }

        // Parse max_age
        if let Some(Value::Int(age)) = options.get("max_age") {
            config.max_age = *age;
        }

        config
    }

    /// Check if the given origin is allowed
    pub fn is_origin_allowed(&self, origin: &str) -> bool {
        if self.origins.iter().any(|o| o == "*") {
            return true;
        }
        self.origins.iter().any(|o| o == origin)
    }

    /// Get the Access-Control-Allow-Origin header value for the given request origin
    pub fn get_allow_origin(&self, request_origin: Option<&str>) -> Option<String> {
        match request_origin {
            Some(origin) if self.is_origin_allowed(origin) => {
                // If credentials are enabled, we must return the specific origin, not *
                if self.credentials {
                    Some(origin.to_string())
                } else if self.origins.iter().any(|o| o == "*") {
                    Some("*".to_string())
                } else {
                    Some(origin.to_string())
                }
            }
            None if !self.credentials && self.origins.iter().any(|o| o == "*") => {
                Some("*".to_string())
            }
            _ => None,
        }
    }

    /// Apply CORS headers to a response Value
    pub fn apply_to_response(
        &self,
        response: &mut HashMap<String, Value>,
        request_origin: Option<&str>,
    ) {
        let mut headers = match response.get("headers") {
            Some(Value::Map(h)) => h.clone(),
            _ => HashMap::new(),
        };

        // Access-Control-Allow-Origin
        if let Some(allow_origin) = self.get_allow_origin(request_origin) {
            headers.insert(
                "access-control-allow-origin".to_string(),
                Value::String(allow_origin),
            );
        }

        // Access-Control-Allow-Methods
        headers.insert(
            "access-control-allow-methods".to_string(),
            Value::String(self.methods.join(", ")),
        );

        // Access-Control-Allow-Headers
        headers.insert(
            "access-control-allow-headers".to_string(),
            Value::String(self.headers.join(", ")),
        );

        // Access-Control-Allow-Credentials
        if self.credentials {
            headers.insert(
                "access-control-allow-credentials".to_string(),
                Value::String("true".to_string()),
            );
        }

        // Access-Control-Max-Age
        headers.insert(
            "access-control-max-age".to_string(),
            Value::String(self.max_age.to_string()),
        );

        response.insert("headers".to_string(), Value::Map(headers));
    }

    /// Create a preflight (OPTIONS) response
    pub fn create_preflight_response(&self, request_origin: Option<&str>) -> Value {
        let mut headers = HashMap::new();

        // Access-Control-Allow-Origin
        if let Some(allow_origin) = self.get_allow_origin(request_origin) {
            headers.insert(
                "access-control-allow-origin".to_string(),
                Value::String(allow_origin),
            );
        }

        // Access-Control-Allow-Methods
        headers.insert(
            "access-control-allow-methods".to_string(),
            Value::String(self.methods.join(", ")),
        );

        // Access-Control-Allow-Headers
        headers.insert(
            "access-control-allow-headers".to_string(),
            Value::String(self.headers.join(", ")),
        );

        // Access-Control-Allow-Credentials
        if self.credentials {
            headers.insert(
                "access-control-allow-credentials".to_string(),
                Value::String("true".to_string()),
            );
        }

        // Access-Control-Max-Age
        headers.insert(
            "access-control-max-age".to_string(),
            Value::String(self.max_age.to_string()),
        );

        create_response_value(204, headers, String::new())
    }
}

/// Result of route lookup with type information
#[derive(Debug, Clone)]
pub enum RouteMatchResult {
    /// Route matched successfully
    Matched {
        handler: Value,
        params: HashMap<String, String>,
        route_index: usize,
    },
    /// Route pattern matched but typed param validation failed
    TypeMismatch {
        param_name: String,
        expected: String,
        got: String,
    },
    /// No route matched
    NotFound,
}

/// Defaults belong to one listener. Parse them at setup, never from a request.
#[derive(Clone, Debug, Default)]
pub(crate) struct ResponseHeaders(axum::http::HeaderMap);

impl ResponseHeaders {
    pub(crate) fn register(&mut self, value: &Value) -> Result<()> {
        use axum::http::{HeaderMap, HeaderName, HeaderValue};
        let Value::Map(values) = value else {
            return Err(IntentError::type_error(
                "response_headers(): expected a map of strings",
            ));
        };
        // A failed registration must not leave a subset of the map installed.
        let mut next = HeaderMap::new();
        for (key, value) in values {
            let name = HeaderName::from_bytes(key.as_bytes())
                .map_err(|_| IntentError::type_error("response_headers(): invalid header name"))?;
            if matches!(
                name.as_str(),
                "set-cookie"
                    | "content-length"
                    | "transfer-encoding"
                    | "content-encoding"
                    | "connection"
                    | "upgrade"
                    | "keep-alive"
                    | "proxy-connection"
                    | "trailer"
                    | "te"
            ) || name.as_str().starts_with("sec-websocket-")
            {
                return Err(IntentError::type_error(format!(
                    "response_headers(): {name} is reserved"
                )));
            }
            let Value::String(text) = value else {
                return Err(IntentError::type_error(
                    "response_headers(): header values must be strings",
                ));
            };
            let value = HeaderValue::from_str(text)
                .ok()
                .filter(|_| text.is_ascii())
                .ok_or_else(|| {
                    IntentError::type_error("response_headers(): invalid header value")
                })?;
            if next
                .try_insert(name, value)
                .map_err(|_| IntentError::type_error("response_headers(): too many headers"))?
                .is_some()
            {
                return Err(IntentError::type_error(
                    "response_headers(): duplicate header name ignoring case",
                ));
            }
        }
        let mut merged = self.0.clone();
        for (name, value) in &next {
            merged
                .try_insert(name.clone(), value.clone())
                .map_err(|_| IntentError::type_error("response_headers(): too many headers"))?;
        }
        // Keep the static contribution bounded before starting either transport.
        let bytes: usize = merged
            .iter()
            .map(|(key, value)| key.as_str().len() + value.len() + 4)
            .sum();
        if bytes > 16 * 1024 {
            return Err(IntentError::type_error(
                "response_headers(): defaults exceed 16 KiB",
            ));
        }
        self.0 = merged;
        Ok(())
    }

    pub(crate) fn sync_headers(&self) -> Vec<tiny_http::Header> {
        self.0
            .iter()
            .map(|(name, value)| {
                tiny_http::Header::from_bytes(name.as_str().as_bytes(), value.as_bytes())
                    .expect("validated ASCII header")
            })
            .collect()
    }

    pub(crate) fn async_headers(&self) -> axum::http::HeaderMap {
        self.0.clone()
    }
}

/// Server state stored in the interpreter
#[derive(Debug, Clone)]
pub struct ServerState {
    pub routes: Vec<(Route, Value, RouteSource)>, // Routes with handlers and source info
    /// Route index for O(1) lookup by (method, segment_count) -> route indices
    route_index: HashMap<(String, usize), Vec<usize>>,
    pub static_dirs: Vec<StaticMount>,
    pub middleware: Vec<Value>, // Middleware functions to run before handlers
    pub hot_reload: bool,       // Whether hot-reload is enabled
    pub shutdown_handlers: Vec<Value>, // Functions to call on server shutdown
    pub cors_config: Option<CorsConfig>, // Optional CORS configuration
    pub csp_config: Option<CspConfig>, // Optional CSP configuration
    pub(crate) response_headers: ResponseHeaders,
    pub error_handler: Option<Value>, // Global error handler callback
    /// Per-route rate overrides keyed by (method, pattern) (#294).
    pub route_rates: HashMap<(String, String), crate::stdlib::rate_limit::RouteRate>,
}

/// A directory mounted by `serve_static`, with its optional served-extension allowlist.
#[derive(Debug, Clone)]
pub struct StaticMount {
    pub prefix: String,
    pub directory: String,
    /// Lowercase extensions (no leading dot) this mount may serve. `None` serves every file.
    pub extensions: Option<Vec<String>>,
}

/// Parse the optional third `serve_static` argument: `map { "extensions": ["css", "png", …] }`.
/// Returns `Ok(None)` when no options are given.
pub fn parse_static_extensions(value: Option<&Value>) -> Result<Option<Vec<String>>> {
    let Some(value) = value else { return Ok(None) };
    let Value::Map(map) = value else {
        return Err(IntentError::type_error(
            "serve_static options must be a Map".to_string(),
        ));
    };
    let mut extensions: Option<Vec<String>> = None;
    for (key, value) in map {
        match (key.as_str(), value) {
            ("extensions", Value::Array(items)) => {
                let mut list = Vec::with_capacity(items.len());
                for item in items {
                    let Value::String(raw) = item else {
                        return Err(IntentError::type_error(
                            "serve_static extensions must be strings".to_string(),
                        ));
                    };
                    let ext = raw.trim().trim_start_matches('.').to_ascii_lowercase();
                    if ext.is_empty() || !ext.chars().all(|c| c.is_ascii_alphanumeric()) {
                        return Err(IntentError::type_error(format!(
                            "serve_static extension {raw:?} must be alphanumeric, e.g. \"css\" or \"woff2\""
                        )));
                    }
                    if !list.contains(&ext) {
                        list.push(ext);
                    }
                }
                if list.is_empty() {
                    return Err(IntentError::type_error(
                        "serve_static extensions must list at least one extension".to_string(),
                    ));
                }
                extensions = Some(list);
            }
            ("extensions", _) => {
                return Err(IntentError::type_error(
                    "serve_static extensions must be an array of strings".to_string(),
                ))
            }
            _ => {
                return Err(IntentError::type_error(format!(
                    "invalid serve_static option: {key}"
                )))
            }
        }
    }
    Ok(extensions)
}

/// Whether a request-relative file path may be served under an optional extension allowlist.
/// With an allowlist, a file with no extension, a dotfile, or an unlisted extension is not served.
/// Callers apply this to the requested name and again to the canonical target, so a symlink
/// named `asset.css` cannot serve a `payload.exe` it points at.
pub fn static_extension_allowed(relative: &str, extensions: Option<&[String]>) -> bool {
    let Some(allowed) = extensions else {
        return true;
    };
    let file_name = relative
        .rsplit(['/', std::path::MAIN_SEPARATOR])
        .next()
        .unwrap_or(relative);
    // Dotfiles are never served under an allowlist, including `.private.json`.
    if file_name.starts_with('.') {
        return false;
    }
    match file_name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => {
            let ext = ext.to_ascii_lowercase();
            allowed.contains(&ext)
        }
        _ => false,
    }
}

impl ServerState {
    pub fn new() -> Self {
        ServerState {
            routes: Vec::new(),
            route_index: HashMap::new(),
            static_dirs: Vec::new(),
            middleware: Vec::new(),
            hot_reload: true, // Enable hot-reload by default in dev
            shutdown_handlers: Vec::new(),
            cors_config: None,
            csp_config: None,
            response_headers: ResponseHeaders::default(),
            error_handler: None,
            route_rates: HashMap::new(),
        }
    }

    pub fn clear(&mut self) {
        self.routes.clear();
        self.route_rates.clear();
        self.route_index.clear();
        self.response_headers = ResponseHeaders::default();
        self.static_dirs.clear();
        self.middleware.clear();
        self.shutdown_handlers.clear();
        // Note: cors_config is NOT cleared - it's typically configured once at startup
    }

    /// Clear routes and middleware for hot-reload, preserving static dirs and shutdown handlers.
    /// Always clears route_index together with routes — they must stay in sync.
    /// If route_index has stale indices pointing into an empty routes vec, find_route panics.
    pub fn clear_routes_and_middleware(&mut self) {
        self.routes.clear();
        self.route_rates.clear();
        self.route_index.clear();
        self.middleware.clear();
    }

    /// Enable CORS with the given configuration
    pub fn enable_cors(&mut self, config: CorsConfig) {
        // Warn about wildcard origin in production
        let is_prod = std::env::var("NTNT_ENV")
            .map(|v| v == "production" || v == "prod")
            .unwrap_or(false);
        if is_prod && config.origins.iter().any(|o| o == "*") {
            eprintln!("[WARN] CORS wildcard origin ('*') in production — consider restricting to specific origins");
        }
        self.cors_config = Some(config);
    }

    /// Get the CORS configuration if enabled
    pub fn get_cors_config(&self) -> Option<&CorsConfig> {
        self.cors_config.as_ref()
    }

    /// Enable CSP with the given configuration
    pub fn enable_csp(&mut self, config: CspConfig) {
        self.csp_config = Some(config);
    }

    /// Disable CSP entirely
    pub fn disable_csp(&mut self) {
        self.csp_config = None;
    }

    /// Get the CSP configuration if enabled
    pub fn get_csp_config(&self) -> Option<&CspConfig> {
        self.csp_config.as_ref()
    }

    pub fn add_shutdown_handler(&mut self, handler: Value) {
        self.shutdown_handlers.push(handler);
    }

    pub fn get_shutdown_handlers(&self) -> &[Value] {
        &self.shutdown_handlers
    }

    pub fn set_error_handler(&mut self, handler: Value) {
        self.error_handler = Some(handler);
    }

    pub fn get_error_handler(&self) -> Option<&Value> {
        self.error_handler.as_ref()
    }

    /// Add a route without source file info (inline routes)
    pub fn add_route(&mut self, method: &str, pattern: &str, handler: Value) {
        self.add_route_with_source(method, pattern, handler, None, HashMap::new());
    }

    /// Returns true if a route with the exact method and pattern is already registered.
    pub fn has_route(&self, method: &str, pattern: &str) -> bool {
        self.routes
            .iter()
            .any(|(route, _, _)| route.method == method && route.pattern == pattern)
    }

    /// Detect if a new route would conflict with existing routes
    ///
    /// Two routes conflict if:
    /// - Same method
    /// - Same number of segments
    /// - At each position: either both are params (ambiguous) or static segments match
    ///
    /// Returns Some(conflicting_pattern) if a conflict is detected, None otherwise.
    pub fn detect_route_conflict(
        &self,
        method: &str,
        new_segments: &[RouteSegment],
    ) -> Option<String> {
        for (route, _, _) in &self.routes {
            if route.method != method {
                continue;
            }

            if route.segments.len() != new_segments.len() {
                continue;
            }

            let mut all_match = true;
            let mut has_ambiguous_params = false;

            for (existing, new) in route.segments.iter().zip(new_segments.iter()) {
                match (existing, new) {
                    // Two statics - must be equal
                    (RouteSegment::Static(a), RouteSegment::Static(b)) => {
                        if a != b {
                            all_match = false;
                            break;
                        }
                    }
                    // Both params - ambiguous!
                    (RouteSegment::Param { .. }, RouteSegment::Param { .. }) => {
                        has_ambiguous_params = true;
                    }
                    // One static, one param - OK, static takes priority
                    _ => {
                        all_match = false;
                        break;
                    }
                }
            }

            if all_match && has_ambiguous_params {
                return Some(route.pattern.clone());
            }
        }

        None
    }

    /// Record a per-route rate (`export let rate`, `rate_<method>` or the
    /// route option map). Invalid rates are an error at registration.
    pub fn set_route_rate(&mut self, method: &str, pattern: &str, rate: &str) -> Result<()> {
        let parsed = crate::stdlib::rate_limit::RouteRate::parse(rate).map_err(|e| {
            IntentError::runtime_error(format!("{method} {pattern}: {e} (or \"off\")"))
        })?;
        self.set_parsed_route_rate(method, pattern, parsed);
        Ok(())
    }

    /// Record an already-validated route rate. The first registration of a
    /// (method, pattern) serves requests, so a later duplicate cannot change
    /// its rate; it is ignored with a warning.
    pub fn set_parsed_route_rate(
        &mut self,
        method: &str,
        pattern: &str,
        rate: crate::stdlib::rate_limit::RouteRate,
    ) {
        if self
            .routes
            .iter()
            .any(|(r, _, _)| r.method == method && r.pattern == pattern)
        {
            eprintln!(
                "[WARN] {method} {pattern} is already registered; the rate on the duplicate registration is ignored"
            );
            return;
        }
        self.route_rates
            .insert((method.to_string(), pattern.to_string()), rate);
    }

    /// Add a route with source file info for hot-reload
    pub fn add_route_with_source(
        &mut self,
        method: &str,
        pattern: &str,
        handler: Value,
        file_path: Option<String>,
        imported_files: HashMap<String, SystemTime>,
    ) {
        let segments = parse_route_pattern(pattern);
        let segment_count = segments.len();
        let route = Route {
            method: method.to_string(),
            pattern: pattern.to_string(),
            segments,
        };

        // Get file mtime if path provided
        let mtime = file_path
            .as_ref()
            .and_then(|p| std::fs::metadata(p).ok().and_then(|m| m.modified().ok()));

        let source = RouteSource {
            file_path,
            mtime,
            imported_files,
        };

        // Add to flat routes list (index is the position)
        let route_idx = self.routes.len();
        self.routes.push((route, handler, source));

        // Add to route index for fast lookup by (method, segment_count)
        let key = (method.to_string(), segment_count);
        self.route_index.entry(key).or_default().push(route_idx);
    }

    pub fn route_count(&self) -> usize {
        self.routes.len()
    }

    /// Find a route and return its index for potential hot-reload
    pub fn find_route(
        &self,
        method: &str,
        path: &str,
    ) -> Option<(Value, HashMap<String, String>, usize)> {
        match self.find_route_typed(method, path) {
            RouteMatchResult::Matched {
                handler,
                params,
                route_index,
            } => Some((handler, params, route_index)),
            _ => None,
        }
    }

    /// Find a route with detailed type validation result
    ///
    /// Uses indexed lookup by (method, segment_count) for O(1) partitioning,
    /// then linear search within the partition (typically 1-5 routes).
    pub fn find_route_typed(&self, method: &str, path: &str) -> RouteMatchResult {
        // Count path segments to narrow down candidates
        let segment_count = route_path_segments(path).count();

        let try_match = |lookup_method: &str| -> RouteMatchResult {
            let key = (lookup_method.to_string(), segment_count);

            // Look up candidate routes by (method, segment_count)
            let candidate_indices = match self.route_index.get(&key) {
                Some(indices) => indices,
                None => return RouteMatchResult::NotFound,
            };

            // Search only the candidates (typically 1-5 routes vs all routes)
            for &index in candidate_indices {
                let (route, handler, _source) = &self.routes[index];
                match match_route_typed(path, route) {
                    MatchResult::Matched(params) => {
                        return RouteMatchResult::Matched {
                            handler: handler.clone(),
                            params,
                            route_index: index,
                        };
                    }
                    MatchResult::TypeMismatch {
                        param_name,
                        expected,
                        got,
                    } => {
                        return RouteMatchResult::TypeMismatch {
                            param_name,
                            expected,
                            got,
                        };
                    }
                    MatchResult::NoMatch => {
                        // Continue looking for a match
                    }
                }
            }

            RouteMatchResult::NotFound
        };

        // Prefer explicit HEAD routes, but fall back to GET per RFC 9110 §9.3.2 only
        // when there is no HEAD route match at all. If an explicit HEAD route matches the
        // path but returns TypeMismatch, preserve that 400-producing result rather than
        // silently bypassing it via GET fallback.
        let direct_match = try_match(method);
        if !matches!(direct_match, RouteMatchResult::NotFound) {
            return direct_match;
        }
        if method == "HEAD" {
            return try_match("GET");
        }

        RouteMatchResult::NotFound
    }

    /// Check if a route needs reloading based on file mtime or imported files
    pub fn needs_reload(&self, route_index: usize) -> bool {
        if !self.hot_reload {
            return false;
        }

        if let Some((_, _, source)) = self.routes.get(route_index) {
            // Check main route file
            if let (Some(file_path), Some(cached_mtime)) = (&source.file_path, &source.mtime) {
                if let Ok(metadata) = std::fs::metadata(file_path) {
                    if let Ok(current_mtime) = metadata.modified() {
                        if current_mtime > *cached_mtime {
                            return true;
                        }
                    }
                }
            }

            // Check imported files
            for (import_path, import_mtime) in &source.imported_files {
                if let Ok(metadata) = std::fs::metadata(import_path) {
                    if let Ok(current_mtime) = metadata.modified() {
                        if current_mtime > *import_mtime {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }

    /// Update a route's handler after hot-reload
    pub fn update_route_handler(
        &mut self,
        route_index: usize,
        new_handler: Value,
        new_imported_files: HashMap<String, SystemTime>,
    ) {
        if let Some((_, handler, source)) = self.routes.get_mut(route_index) {
            *handler = new_handler;
            // Update mtime
            if let Some(file_path) = &source.file_path {
                source.mtime = std::fs::metadata(file_path)
                    .ok()
                    .and_then(|m| m.modified().ok());
            }
            // Update imported files
            source.imported_files = new_imported_files;
        }
    }

    /// Get the source info for a route
    pub fn get_route_source(&self, route_index: usize) -> Option<&RouteSource> {
        self.routes.get(route_index).map(|(_, _, source)| source)
    }

    pub fn add_static_dir(&mut self, prefix: String, directory: String) {
        self.add_static_dir_with_extensions(prefix, directory, None);
    }

    pub fn add_static_dir_with_extensions(
        &mut self,
        prefix: String,
        directory: String,
        extensions: Option<Vec<String>>,
    ) {
        self.static_dirs.push(StaticMount {
            prefix,
            directory,
            extensions,
        });
    }

    pub fn add_middleware(&mut self, handler: Value) {
        self.middleware.push(handler);
    }

    pub fn find_static_file(&self, path: &str) -> Option<(String, String)> {
        for mount in &self.static_dirs {
            let (prefix, directory) = (&mount.prefix, &mount.directory);
            // Check if path starts with prefix
            let prefix_path = if prefix.ends_with('/') {
                prefix.clone()
            } else {
                format!("{}/", prefix)
            };
            if path.starts_with(&prefix_path) || path == prefix.trim_end_matches('/') {
                // Get the relative path after the prefix
                let relative = if path == prefix.trim_end_matches('/') {
                    "index.html".to_string()
                } else {
                    path.strip_prefix(&prefix_path).unwrap_or("").to_string()
                };

                // Handle empty relative path (root of static dir)
                let relative = if relative.is_empty() {
                    "index.html".to_string()
                } else {
                    relative
                };

                // Security: reject any path traversal attempts before even constructing the path
                // Check for ".." in the relative path (could be encoded or normalized)
                if relative.contains("..") || relative.contains('\0') {
                    return None; // Path traversal attempt - reject
                }

                // Also check for encoded traversal patterns
                let decoded =
                    urlencoding::decode(&relative).unwrap_or_else(|_| relative.clone().into());
                if decoded.contains("..") {
                    return None; // Encoded path traversal attempt - reject
                }

                // Served-extension allowlist: unlisted, extensionless and dotfile paths are not served.
                if !static_extension_allowed(&relative, mount.extensions.as_deref()) {
                    return None;
                }

                // Construct full filesystem path
                let full_path = std::path::Path::new(directory).join(&relative);

                // Security: ensure we're not escaping the directory (path traversal)
                // Use canonicalize when file exists for the strongest guarantee
                if let Ok(canonical) = full_path.canonicalize() {
                    if let Ok(base_canonical) = std::path::Path::new(directory).canonicalize() {
                        if canonical.starts_with(&base_canonical) {
                            // The allowlist also governs the resolved target, not just the link name.
                            if !static_extension_allowed(
                                &canonical.to_string_lossy(),
                                mount.extensions.as_deref(),
                            ) {
                                return None;
                            }
                            return Some((canonical.to_string_lossy().to_string(), relative));
                        }
                    }
                    // File exists but is outside the base directory - reject
                    return None;
                }

                // File doesn't exist - still return the path for 404 handling
                // but only if we've already validated no traversal patterns above
                // The path is safe because we rejected ".." and null bytes
                return Some((full_path.to_string_lossy().to_string(), relative));
            }
        }
        None
    }

    pub fn get_middleware(&self) -> &[Value] {
        &self.middleware
    }
}

impl Default for ServerState {
    fn default() -> Self {
        Self::new()
    }
}

/// Parse a route pattern into segments
/// e.g., "/users/{id}/posts/{post_id}" -> [Static("users"), Param("id"), Static("posts"), Param("post_id")]
fn parse_route_pattern(pattern: &str) -> Vec<RouteSegment> {
    pattern
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|segment| {
            if segment.starts_with('{') && segment.ends_with('}') {
                let inner = &segment[1..segment.len() - 1];
                // Check for type annotation: {name: Type}
                if let Some(colon_pos) = inner.find(':') {
                    let name = inner[..colon_pos].trim().to_string();
                    let param_type = Some(inner[colon_pos + 1..].trim().to_string());
                    RouteSegment::Param { name, param_type }
                } else {
                    RouteSegment::Param {
                        name: inner.to_string(),
                        param_type: None,
                    }
                }
            } else {
                RouteSegment::Static(segment.to_string())
            }
        })
        .collect()
}

/// Parse a route pattern with typed parameter info from AST
pub fn parse_pattern_with_types(
    pattern: &str,
    typed_params: &[crate::ast::TypedRouteParam],
) -> Vec<RouteSegment> {
    use std::collections::HashMap;

    // Build a map of param name -> type for lookup
    let type_map: HashMap<&str, Option<&str>> = typed_params
        .iter()
        .map(|p| (p.name.as_str(), p.param_type.as_deref()))
        .collect();

    pattern
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|segment| {
            if segment.starts_with('{') && segment.ends_with('}') {
                let inner = &segment[1..segment.len() - 1];
                // Extract just the name (strip any inline type annotation)
                let name = if let Some(colon_pos) = inner.find(':') {
                    inner[..colon_pos].trim()
                } else {
                    inner.trim()
                };

                // Look up type from the typed_params or use inline annotation
                let param_type = if let Some(Some(t)) = type_map.get(name) {
                    Some((*t).to_string())
                } else {
                    inner
                        .find(':')
                        .map(|colon_pos| inner[colon_pos + 1..].trim().to_string())
                };

                RouteSegment::Param {
                    name: name.to_string(),
                    param_type,
                }
            } else {
                RouteSegment::Static(segment.to_string())
            }
        })
        .collect()
}

/// Match result indicating success or typed parameter failure
pub enum MatchResult {
    /// Route matched, returns extracted parameters
    Matched(HashMap<String, String>),
    /// Route pattern matched but typed param validation failed (return 400)
    TypeMismatch {
        param_name: String,
        expected: String,
        got: String,
    },
    /// Route pattern did not match
    NoMatch,
}

/// The segments the router matches in a request path: empty segments are
/// ignored, so `//admin`, `/admin/` and `/admin` select the same route.
/// Code that decides about a route (auth) uses [`canonical_route_path`].
pub fn route_path_segments(path: &str) -> impl Iterator<Item = &str> {
    path.split('/').filter(|segment| !segment.is_empty())
}

/// `path` as the router matches it: `/` followed by its non-empty segments.
pub fn canonical_route_path(path: &str) -> String {
    let mut canonical = String::with_capacity(path.len());
    for segment in route_path_segments(path) {
        canonical.push('/');
        canonical.push_str(segment);
    }
    if canonical.is_empty() {
        canonical.push('/');
    }
    canonical
}

/// Match a URL path with type validation, returning detailed result
pub fn match_route_typed(path: &str, route: &Route) -> MatchResult {
    let path_segments: Vec<&str> = route_path_segments(path).collect();

    if path_segments.len() != route.segments.len() {
        return MatchResult::NoMatch;
    }

    let mut params = HashMap::new();

    for (path_seg, route_seg) in path_segments.iter().zip(route.segments.iter()) {
        match route_seg {
            RouteSegment::Static(expected) => {
                if path_seg != expected {
                    return MatchResult::NoMatch;
                }
            }
            RouteSegment::Param { name, param_type } => {
                // Validate type if specified
                if let Some(type_name) = param_type {
                    match type_name.as_str() {
                        "Int" => {
                            if path_seg.parse::<i64>().is_err() {
                                return MatchResult::TypeMismatch {
                                    param_name: name.clone(),
                                    expected: "Int".to_string(),
                                    got: path_seg.to_string(),
                                };
                            }
                        }
                        "Float" if path_seg.parse::<f64>().is_err() => {
                            return MatchResult::TypeMismatch {
                                param_name: name.clone(),
                                expected: "Float".to_string(),
                                got: path_seg.to_string(),
                            };
                        }
                        // String type (or unknown) - always matches
                        _ => {}
                    }
                }
                params.insert(name.clone(), path_seg.to_string());
            }
        }
    }

    MatchResult::Matched(params)
}

/// Convert a tiny_http Request to an Intent Value
pub fn request_to_value(
    request: &tiny_http::Request,
    params: HashMap<String, String>,
    body: String,
    body_bytes: Vec<u8>,
) -> Value {
    let mut req_map: HashMap<String, Value> = HashMap::new();

    // Method
    req_map.insert(
        "method".to_string(),
        Value::String(request.method().to_string()),
    );

    // URL and path
    let url = request.url().to_string();
    let path = url.split('?').next().unwrap_or(&url).to_string();
    req_map.insert("url".to_string(), Value::String(url.clone()));
    req_map.insert("path".to_string(), Value::String(path));

    // Query string
    let query = if url.contains('?') {
        url.split('?').nth(1).unwrap_or("").to_string()
    } else {
        String::new()
    };
    req_map.insert("query".to_string(), Value::String(query.clone()));

    // Parse query params into a map (URL-decode values)
    let mut query_params: HashMap<String, Value> = HashMap::new();
    if !query.is_empty() {
        for pair in query.split('&') {
            if let Some((key, value)) = pair.split_once('=') {
                // URL-decode the value to handle encoded characters like %2F -> /
                let decoded_value = urlencoding::decode(value)
                    .unwrap_or_else(|_| value.into())
                    .to_string();
                query_params.insert(key.to_string(), Value::String(decoded_value));
            }
        }
    }
    req_map.insert("query_params".to_string(), Value::Map(query_params));

    // Route params (from path like /users/{id})
    let param_map: HashMap<String, Value> = params
        .into_iter()
        .map(|(k, v)| (k, Value::String(v)))
        .collect();
    req_map.insert("params".to_string(), Value::Map(param_map));

    // Headers
    let mut headers: HashMap<String, Value> = HashMap::new();
    let mut client_ip: Option<String> = None;
    let mut request_id: Option<String> = None;

    for header in request.headers() {
        let field_lower = header.field.to_string().to_lowercase();
        let value = header.value.to_string();

        // Extract proxy headers
        if field_lower == "x-forwarded-for" {
            // X-Forwarded-For can be comma-separated, take the first (original client)
            client_ip = Some(value.split(',').next().unwrap_or(&value).trim().to_string());
        } else if field_lower == "x-real-ip" && client_ip.is_none() {
            client_ip = Some(value.clone());
        } else if field_lower == "x-request-id" {
            request_id = Some(value.clone());
        }

        headers.insert(field_lower, Value::String(value));
    }
    let is_multipart = headers
        .get("content-type")
        .and_then(|value| match value {
            Value::String(content_type) => Some(is_multipart_content_type(content_type)),
            _ => None,
        })
        .unwrap_or(false);
    req_map.insert("headers".to_string(), Value::Map(headers));

    req_map.insert("body".to_string(), Value::String(body));
    let exposed_body_bytes = if is_multipart {
        Value::byte_array(body_bytes)
    } else {
        Value::array(Vec::new())
    };
    req_map.insert("body_bytes".to_string(), exposed_body_bytes);

    // Preserve the socket peer independently from proxy-derived compatibility fields.
    let peer_ip = request
        .remote_addr()
        .map(|addr| addr.ip().to_string())
        .unwrap_or_else(|| "unknown".to_string());
    let ip = client_ip.unwrap_or_else(|| peer_ip.clone());
    req_map.insert("ip".to_string(), Value::String(ip));
    req_map.insert("peer_ip".to_string(), Value::String(peer_ip));
    // Trusted client IP (NTNT_TRUSTED_PROXIES); `ip` above keeps legacy behaviour.
    let peer_addr = request
        .remote_addr()
        .map(|addr| addr.ip())
        .unwrap_or_else(crate::stdlib::client_ip::unknown_peer);
    let trusted_client_ip = crate::stdlib::client_ip::resolve_string(peer_addr, |name| {
        request
            .headers()
            .iter()
            .filter(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name))
            .map(|h| h.value.as_str())
            .collect()
    });
    req_map.insert("client_ip".to_string(), Value::String(trusted_client_ip));

    // Request ID (from header or generate one)
    let id = request_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    req_map.insert("id".to_string(), Value::String(id));

    // Protocol (assume HTTP unless X-Forwarded-Proto says HTTPS)
    let protocol =
        headers_get_string(&req_map, "x-forwarded-proto").unwrap_or_else(|| "http".to_string());
    req_map.insert("protocol".to_string(), Value::String(protocol));

    // Empty context map for middleware to populate (e.g., authenticated user, feature flags)
    req_map.insert("context".to_string(), Value::Map(HashMap::new()));

    Value::Map(req_map)
}

/// Helper to get a string from the headers map
fn headers_get_string(req_map: &HashMap<String, Value>, key: &str) -> Option<String> {
    if let Some(Value::Map(headers)) = req_map.get("headers") {
        if let Some(Value::String(value)) = headers.get(key) {
            return Some(value.clone());
        }
    }
    None
}

/// Convert Intent Value to JSON for response serialization in module tests.
#[cfg(test)]
fn intent_value_to_json(value: &Value) -> serde_json::Value {
    crate::stdlib::json::intent_value_to_json(value)
}

/// Create a response Value with given status, headers, and body
fn create_response_value(status: i64, headers: HashMap<String, Value>, body: String) -> Value {
    let mut response_map: HashMap<String, Value> = HashMap::new();
    response_map.insert("status".to_string(), Value::Int(status));
    // Add default security headers, then merge with provided headers (which override defaults)
    let mut final_headers: HashMap<String, Value> = HashMap::new();
    final_headers.insert(
        "x-content-type-options".to_string(),
        Value::String("nosniff".to_string()),
    );
    final_headers.insert(
        "x-frame-options".to_string(),
        Value::String("DENY".to_string()),
    );
    final_headers.insert(
        "referrer-policy".to_string(),
        Value::String("strict-origin-when-cross-origin".to_string()),
    );
    // Merge with provided headers (overrides defaults)
    for (key, value) in headers {
        final_headers.insert(key, value);
    }
    response_map.insert("headers".to_string(), Value::Map(final_headers));
    response_map.insert("body".to_string(), Value::String(body));
    Value::Map(response_map)
}

/// Initialize the std/http/server module
pub fn init() -> HashMap<String, Value> {
    let mut module: HashMap<String, Value> = HashMap::new();

    // @ntnt sse
    // @module std/http/server
    // @signature sse(bus: Broadcast, options?: Map) -> Response
    // Return a Server-Sent Events stream of a broadcast bus from a GET handler.
    //
    // Middleware, authentication, status and headers apply as for any response;
    // the stream opens only if this is the final response. The worker is released
    // immediately: the open connection holds no interpreter. Events published
    // after the stream opens are delivered; there is no replay. A comment
    // heartbeat keeps proxies from timing out. Slow clients that fall behind the
    // bus capacity are disconnected and should reconnect and refetch state.
    // Options: `heartbeat_ms` (1000-300000, default 15000), `retry_ms` (client
    // reconnect delay hint). HEAD and non-2xx responses never open a stream.
    // The process stream limit is 1024 by default (503 beyond it); configure
    // max_connections in listen's `realtime` map. Disconnect releases the permit.
    // @param bus A Broadcast from std/concurrent broadcast()
    // @param options Optional map with `heartbeat_ms` and `retry_ms`
    // @returns A streaming response
    // @see_also broadcast, publish
    // @since v0.6.0
    // @example get("/events", fn(req) { sse(bus) }) => Unit ~ "Stream a bus to browsers via EventSource"
    module.insert(
        "sse".to_string(),
        Value::NativeFunction {
            name: "sse".to_string(),
            arity: 1,
            max_arity: 2,
            requires: None,
            func: crate::stdlib::realtime::sse_response,
        },
    );

    // @ntnt ws_endpoint
    // @module std/http/server
    // @signature ws_endpoint(name: String, on_message: Function, options?: Map) -> WebSocketEndpoint
    // Register a WebSocket endpoint during application setup.
    //
    // Call it at the top level of your app, like a route; calling it while the
    // server is serving is an error. `on_message(conn, message, state)` runs on
    // an HTTP worker for each message, one at a time per connection, and returns
    // the next state (a plain value or `Ok(state)`; `Err` or a runtime error
    // closes the connection with 1011). `message` is
    // `map { "kind": "text"|"binary", "data": String|Array<Int> }`.
    // Options: `on_open(conn, state) -> state`, `on_close(state, info)` (best
    // effort after the socket is gone; info has `code` and `reason`; skipped
    // if an earlier callback is still running or after a development reload),
    // `origins` (exact allowed
    // Origins), `allow_missing_origin` (for non-browser clients),
    // `callback_timeout_ms` (100-300000, default 30000, counted from when the
    // message is queued: past it the connection closes with 1011; a callback
    // already running is not interrupted), `max_lifetime_ms` (1000-86400000,
    // default 300000: the connection then closes with 1001 and the client
    // reconnects through the normal HTTP pipeline; never unlimited). In
    // development, a successful hot reload (main file, route file, middleware
    // or lib) closes open connections with 1012; callbacks still queued for them
    // and their `on_close` are not run on the reloaded code. With several
    // development workers only worker 0 reloads: until the server restarts, the
    // others run no callbacks and close the sockets they accept with 1012. Without `origins`, the origin of `SITE_URL` is
    // allowed; in development, localhost origins are allowed; in production
    // with neither, registration fails. Request Host headers are never trusted.
    // @param name Stable endpoint name (letters, digits, `_`, `-`, `.`)
    // @param on_message Function(conn, message, state) returning the next state
    // @param options Optional map: on_open, on_close, origins, allow_missing_origin, callback_timeout_ms, max_lifetime_ms
    // @returns A WebSocketEndpoint for websocket()
    // @see_also websocket, ws_send, ws_close
    // @since v0.6.1
    // @example let echo = ws_endpoint("echo", fn(conn, message, state) { ws_send(conn, message["data"]); state }) => WebSocketEndpoint ~ "Echo every message"
    // @example let chat = ws_endpoint("chat", on_message, map { "origins": ["https://app.example.com"], "on_open": on_open }) => WebSocketEndpoint ~ "Explicit trusted origin and an open hook"
    // @error RuntimeError ~ "ws_endpoint() can only be called during application setup, before the server starts serving" fix: "Call ws_endpoint at the top level of the app, before listen()"
    // @error RuntimeError ~ "ws_endpoint needs trusted origins in production: set SITE_URL or pass the `origins` option" fix: "Set SITE_URL or pass the origins option"
    // @error TypeError ~ "ws_endpoint() name must be 1-64 characters of letters, digits, '_', '-' or '.'" fix: "Use a short stable name such as chat"
    // @error TypeError ~ "unknown ws_endpoint() option" fix: "Use on_open, on_close, origins, allow_missing_origin, callback_timeout_ms or max_lifetime_ms"
    module.insert(
        "ws_endpoint".to_string(),
        Value::NativeFunction {
            name: "ws_endpoint".to_string(),
            arity: 2,
            max_arity: 3,
            requires: Some(crate::interpreter::RuntimeCapability::HttpServer),
            func: |_| {
                Err(crate::error::IntentError::runtime_error(
                    "ws_endpoint() requires interpreter context",
                ))
            },
        },
    );

    // @ntnt websocket
    // @module std/http/server
    // @signature websocket(endpoint: WebSocketEndpoint, options?: Map) -> Response
    // Accept a WebSocket from a GET handler.
    //
    // Middleware and your own authorization run first; the connection is
    // upgraded only if this is the final, successful response. Denials and
    // redirects are sent as ordinary HTTP. `state` is the connection's initial
    // state: JSON data only (no functions, handles or secrets), at most 16 KiB.
    // It is passed to each callback and replaced by its return value. `source`
    // forwards a broadcast: each `publish()` after the upgrade is sent as one
    // text message holding the published JSON value (SSE `event`/`id` are not
    // added). JSON above the connection's message limit (`max_event_bytes`,
    // capped at 256 KiB) closes that socket with 1009; publication and other
    // subscribers are unaffected. A connection that falls behind the bus
    // capacity is closed with 1013; reconnect and refetch state. The source
    // subscription is released before the close handshake and `on_close`.
    // Requires the async server (`ntnt run`); `ntnt test` returns 501.
    // @param endpoint A WebSocketEndpoint from ws_endpoint()
    // @param options Optional map with `state` and `source` (a Broadcast)
    // @returns An upgrade response
    // @see_also ws_endpoint, ws_send, ws_close
    // @since v0.6.1
    // @example get("/ws", fn(req) { websocket(echo, map { "state": map { "count": 0 } }) }) => Unit ~ "Accept a WebSocket"
    // @example websocket(chat, map { "state": map { "user": user["id"] } }) => Response ~ "Store the authenticated user's ID in state"
    // @example websocket(live, map { "source": feed }) => Response ~ "Forward a broadcast to the socket"
    // @error TypeError ~ "websocket() source must be a Broadcast from broadcast()" fix: "Pass the value returned by broadcast()"
    // @error TypeError ~ "websocket() requires an endpoint from ws_endpoint() as its first argument" fix: "Pass the value returned by ws_endpoint()"
    // @error TypeError ~ "WebSocket state must be JSON data" fix: "Store only Maps, Arrays, Strings, numbers, Bools or None"
    // @error TypeError ~ "WebSocket state is N bytes; the limit is 16384" fix: "Keep state small; store IDs and look records up in callbacks"
    module.insert(
        "websocket".to_string(),
        Value::NativeFunction {
            name: "websocket".to_string(),
            arity: 1,
            max_arity: 2,
            requires: None,
            func: crate::stdlib::websocket::websocket_response,
        },
    );

    // @ntnt ws_send
    // @module std/http/server
    // @signature ws_send(conn: WebSocket, data: String | Array<Int>) -> Result<Unit, String>
    // Queue one message on a WebSocket connection.
    //
    // A String is sent as text; an Array of Ints from 0 to 255 as binary.
    // `Ok` means the message was queued, not that the client received it. Each
    // connection queues at most 16 messages / 256 KiB; beyond that, or after
    // the connection closes, the result is `Err`. Never waits for the socket.
    // @param conn The connection passed to a callback
    // @param data A String (text) or Array of 0-255 Ints (binary)
    // @returns Ok(()) when queued, Err(reason) otherwise
    // @see_also ws_endpoint, ws_close
    // @since v0.6.1
    // @example ws_send(conn, "hello") => Ok(()) ~ "Send a text message"
    // @example ws_send(conn, [0, 1, 255]) => Ok(()) ~ "Send a binary message"
    // @error TypeError ~ "ws_send() data must be a String (text) or Array of 0-255 Ints (binary)" fix: "Convert the value with str() (or JSON-encode it) or send bytes as Ints from 0 to 255"
    // @error TypeError ~ "ws_send() requires a WebSocket connection as its first argument" fix: "Pass the conn argument your callback received"
    module.insert(
        "ws_send".to_string(),
        Value::NativeFunction {
            name: "ws_send".to_string(),
            arity: 2,
            max_arity: 2,
            requires: None,
            func: crate::stdlib::websocket::ws_send_value,
        },
    );

    // @ntnt ws_close
    // @module std/http/server
    // @signature ws_close(conn: WebSocket, code?: Int, reason?: String) -> Result<Unit, String>
    // Close a WebSocket after its queued messages are written.
    //
    // `code` is 1000 (default) or an application code from 3000 to 4999;
    // `reason` is at most 123 bytes. Calling it again, or after the connection
    // has closed, is harmless.
    // @param conn The connection passed to a callback
    // @param code Optional close code
    // @param reason Optional close reason
    // @returns Ok(()) if the connection was open, Err otherwise
    // @see_also ws_endpoint, ws_send
    // @since v0.6.1
    // @example ws_close(conn, 4000, "done") => Ok(()) ~ "Close with an application code"
    // @example ws_close(conn) => Ok(()) ~ "Normal close (1000)"
    // @error TypeError ~ "ws_close() code must be 1000 or an application code from 3000 to 4999" fix: "Use 1000 or a code from 3000 to 4999"
    // @error TypeError ~ "ws_close() reason must be at most 123 bytes" fix: "Shorten the reason"
    module.insert(
        "ws_close".to_string(),
        Value::NativeFunction {
            name: "ws_close".to_string(),
            arity: 1,
            max_arity: 3,
            requires: None,
            func: crate::stdlib::websocket::ws_close_value,
        },
    );

    // @ntnt text
    // @module std/http/server
    // @module_description HTTP response builders for server route handlers
    // @signature text(body: String) -> Response
    // Create a plain-text HTTP response with status 200.
    //
    // Wraps the given string in a Response map with Content-Type set to
    // `text/plain; charset=utf-8` and cache-control headers that prevent
    // browser caching of dynamic content.
    // @param body The plain-text string to send as the response body.
    // @returns A Response map with status 200, text/plain content-type, and no-cache headers.
    // @see_also html, json, status, redirect, response
    // @since v0.1.0
    // @tags #http, #server
    // @example text("Hello, World!") => Response { status: 200, body: "Hello, World!" } ~ "Plain text response"
    // @error TypeError ~ "text() requires a string" fix: "Pass a String value as the argument"
    module.insert(
        "text".to_string(),
        Value::NativeFunction {
            name: "text".to_string(),
            arity: 1,
            max_arity: 1,
            requires: None,
            func: |args| {
                match &args[0] {
                    Value::String(body) => {
                        let mut headers = HashMap::new();
                        headers.insert(
                            "content-type".to_string(),
                            Value::String("text/plain; charset=utf-8".to_string()),
                        );
                        // Prevent caching for dynamic text content
                        headers.insert(
                            "cache-control".to_string(),
                            Value::String("no-cache, no-store, must-revalidate".to_string()),
                        );
                        Ok(create_response_value(200, headers, body.clone()))
                    }
                    _ => Err(IntentError::type_error(
                        "text() requires a string".to_string(),
                    )),
                }
            },
        },
    );

    // @ntnt html
    // @module std/http/server
    // @signature html(body: String, status_code?: Int) -> Response
    // Create an HTML HTTP response.
    //
    // Returns a Response map with Content-Type `text/html; charset=utf-8`.
    // Accepts an optional second argument to override the default 200 status code.
    // Includes cache-control and pragma headers to prevent browser caching of
    // dynamic HTML content.
    // @param body The HTML string to send as the response body.
    // @param status_code Optional HTTP status code (defaults to 200).
    // @returns A Response map with the given status, text/html content-type, and no-cache headers.
    // @see_also text, json, status, redirect, response
    // @since v0.1.0
    // @tags #http, #server
    // @example html("<h1>Hello</h1>") => Response { status: 200, body: "<h1>Hello</h1>" } ~ "HTML response"
    // @example html("<h1>Not Found</h1>", 404) => Response { status: 404 } ~ "HTML with custom status"
    // @example html("<h1>Hi</h1>", 200, map { "x-custom": "value" }) ~ "HTML with custom headers"
    // @error TypeError ~ "html() requires 1 to 3 arguments (body, optional status_code, optional headers)" fix: "Pass 1 to 3 arguments"
    // @error TypeError ~ "html() body must be a string" fix: "Ensure the first argument is a String"
    // @error TypeError ~ "html() status code must be an integer" fix: "Pass an Int as the second argument"
    // @error TypeError ~ "html() headers must be a map" fix: "Pass a Map as the third argument"
    module.insert(
        "html".to_string(),
        Value::NativeFunction {
            name: "html".to_string(),
            arity: 1,
            max_arity: 3,
            requires: None,
            func: |args| {
                if args.is_empty() || args.len() > 3 {
                    return Err(IntentError::type_error(
                        "html() requires 1 to 3 arguments (body, optional status_code, optional headers)".to_string(),
                    ));
                }

                let body = match &args[0] {
                    Value::String(s) => s.clone(),
                    _ => {
                        return Err(IntentError::type_error(
                            "html() body must be a string".to_string(),
                        ))
                    }
                };

                let status_code = if args.len() >= 2 {
                    match &args[1] {
                        Value::Int(code) => *code,
                        _ => {
                            return Err(IntentError::type_error(
                                "html() status code must be an integer".to_string(),
                            ))
                        }
                    }
                } else {
                    200
                };

                let mut headers = HashMap::new();
                headers.insert(
                    "content-type".to_string(),
                    Value::String("text/html; charset=utf-8".to_string()),
                );
                // Prevent browser caching of dynamic HTML content
                headers.insert(
                    "cache-control".to_string(),
                    Value::String("no-cache, no-store, must-revalidate".to_string()),
                );
                headers.insert("pragma".to_string(), Value::String("no-cache".to_string()));

                // Merge custom headers (3rd argument) if provided
                if args.len() == 3 {
                    match &args[2] {
                        Value::Map(custom) => {
                            for (key, value) in custom {
                                headers.insert(key.to_lowercase(), value.clone());
                            }
                        }
                        _ => {
                            return Err(IntentError::type_error(
                                "html() headers must be a map".to_string(),
                            ))
                        }
                    }
                }

                Ok(create_response_value(status_code, headers, body))
            },
        },
    );

    // @ntnt json
    // @module std/http/server
    // @signature json(data: Any, status_code?: Int) -> Response
    // Create a JSON HTTP response.
    //
    // Serializes the given value (typically a Map or Array) to a JSON string
    // and returns a Response with Content-Type `application/json`. Accepts an
    // optional second argument to override the default 200 status code. Includes
    // cache-control headers to prevent browser caching of API responses.
    // @param data The value to serialize as JSON (Map, Array, String, Int, Float, Bool, or Unit).
    // @param status_code Optional HTTP status code (defaults to 200).
    // @returns A Response map with the given status, application/json content-type, and no-cache headers.
    // @see_also text, html, status, redirect, response, parse_json
    // @since v0.1.0
    // @tags #http, #server
    // @example json(map { "ok": true }) => Response { status: 200, body: "{\"ok\":true}" } ~ "JSON response"
    // @example json(map { "error": "not found" }, 404) => Response { status: 404 } ~ "JSON with custom status"
    // @error TypeError ~ "json() requires 1 or 2 arguments (data, optional status_code)" fix: "Pass 1 or 2 arguments"
    // @error TypeError ~ "json() status code must be an integer" fix: "Pass an Int as the second argument"
    module.insert(
        "json".to_string(),
        Value::NativeFunction {
            name: "json".to_string(),
            arity: 1,
            max_arity: 3,
            requires: None,
            func: |args| {
                if args.is_empty() || args.len() > 3 {
                    return Err(IntentError::type_error(
                        "json() requires 1 to 3 arguments (data, optional status_code, optional headers)".to_string(),
                    ));
                }

                let status_code = if args.len() >= 2 {
                    match &args[1] {
                        Value::Int(code) => *code,
                        _ => {
                            return Err(IntentError::type_error(
                                "json() status code must be an integer".to_string(),
                            ))
                        }
                    }
                } else {
                    200
                };

                // Warn if a string that looks like JSON is passed — likely double-encoding
                // (user did json(stringify(data)) instead of json(data))
                if let Value::String(s) = &args[0] {
                    let trimmed = s.trim();
                    if (trimmed.starts_with('{') && trimmed.ends_with('}'))
                        || (trimmed.starts_with('[') && trimmed.ends_with(']'))
                    {
                        eprintln!(
                            "[WARN] json() received a string that looks like JSON. \
                             This will double-encode it. Pass the map/array directly \
                             to json() instead of calling stringify() first."
                        );
                    }
                }

                let json_value = crate::stdlib::json::intent_value_to_json_reject(&args[0])?;
                let body = json_value.to_string();
                let mut headers = HashMap::new();
                headers.insert(
                    "content-type".to_string(),
                    Value::String("application/json".to_string()),
                );
                // Prevent browser caching of API responses
                headers.insert(
                    "cache-control".to_string(),
                    Value::String("no-cache, no-store, must-revalidate".to_string()),
                );

                // Merge custom headers (3rd argument) if provided
                if args.len() == 3 {
                    match &args[2] {
                        Value::Map(custom) => {
                            for (key, value) in custom {
                                headers.insert(key.to_lowercase(), value.clone());
                            }
                        }
                        _ => {
                            return Err(IntentError::type_error(
                                "json() headers must be a map".to_string(),
                            ))
                        }
                    }
                }

                Ok(create_response_value(status_code, headers, body))
            },
        },
    );

    // @ntnt status
    // @module std/http/server
    // @signature status(code: Int, body: String) -> Response
    // Create a plain-text HTTP response with an explicit status code.
    //
    // Returns a Response map with the specified status code, Content-Type
    // `text/plain; charset=utf-8`, and the provided body string.
    // @param code The HTTP status code (e.g., 201, 400, 503).
    // @param body The plain-text body string.
    // @returns A Response map with the given status and text/plain content-type.
    // @see_also text, html, json, redirect, error, response
    // @since v0.1.0
    // @tags #http, #server
    // @example status(201, "Created") => Response { status: 201, body: "Created" } ~ "Custom status response"
    // @error TypeError ~ "status() requires int and string" fix: "Pass an Int status code and a String body"
    module.insert(
        "status".to_string(),
        Value::NativeFunction {
            name: "status".to_string(),
            arity: 2,
            max_arity: 2,
            requires: None,
            func: |args| match (&args[0], &args[1]) {
                (Value::Int(code), Value::String(body)) => {
                    let mut headers = HashMap::new();
                    headers.insert(
                        "content-type".to_string(),
                        Value::String("text/plain; charset=utf-8".to_string()),
                    );
                    Ok(create_response_value(*code, headers, body.clone()))
                }
                _ => Err(IntentError::type_error(
                    "status() requires int and string".to_string(),
                )),
            },
        },
    );

    // @ntnt check_limit
    // @module std/http/server
    // @signature check_limit(key: String, rate: String) -> Map
    // Count one event against an app-defined rate-limit key in this process.
    //
    // For limits the server cannot see, such as per email address, account or
    // form + client IP. Uses the same GCRA store design as the built-in limiter
    // (process memory, bounded by NTNT_RATE_LIMIT_MAX_KEYS, resets on restart,
    // not shared across hosts) but works whether or not NTNT_RATE_LIMIT is on:
    // calling it is the opt-in. Keys are hashed; the raw key is not retained.
    // Shared across all HTTP worker interpreters in the process.
    // @param key Any string identifying what is limited, e.g. "contact-email:" + email.
    // @param rate "N/second", "N/minute", "N/hour" or "N/day".
    // @returns map { allowed: Bool, limit: Int, remaining: Int, retry_after: Int, reset: Int } (seconds).
    // @see_also too_many_requests
    // @since v0.6.0
    // @tags #http, #server, #security
    // @example check_limit("contact-email:" + email, "3/day")["allowed"] => true ~ "First submission today"
    // @example check_limit("login:" + req.client_ip, "5/minute")["remaining"] => 4 ~ "Budget left after the first attempt"
    // @error TypeError ~ "check_limit() requires a key string and a rate string" fix: "Pass two strings"
    // @error RuntimeError ~ "invalid rate" fix: "Use N/second|minute|hour|day, e.g. \"5/minute\""
    module.insert(
        "check_limit".to_string(),
        Value::NativeFunction {
            name: "check_limit".to_string(),
            arity: 2,
            max_arity: 2,
            requires: None,
            func: |args| match (&args[0], &args[1]) {
                (Value::String(key), Value::String(rate)) => {
                    let spec = crate::stdlib::rate_limit::RateSpec::parse(rate)
                        .map_err(IntentError::runtime_error)?;
                    let d = crate::stdlib::rate_limit::check_key(key, spec);
                    let mut out = HashMap::new();
                    out.insert("allowed".to_string(), Value::Bool(d.allowed));
                    out.insert("limit".to_string(), Value::Int(d.limit as i64));
                    out.insert("remaining".to_string(), Value::Int(d.remaining as i64));
                    out.insert(
                        "retry_after".to_string(),
                        Value::Int(d.retry_after_secs as i64),
                    );
                    out.insert("reset".to_string(), Value::Int(d.reset_secs as i64));
                    Ok(Value::Map(out))
                }
                _ => Err(IntentError::type_error(
                    "check_limit() requires a key string and a rate string".to_string(),
                )),
            },
        },
    );

    // @ntnt too_many_requests
    // @module std/http/server
    // @signature too_many_requests(result?: Map) -> Response
    // Create a 429 Too Many Requests response.
    //
    // Pass the map returned by `check_limit` to set `Retry-After` and the
    // `RateLimit-Limit/Remaining/Reset` headers; without it `Retry-After` is 60.
    // @param result Optional check_limit result.
    // @returns A 429 text/plain Response with Retry-After and no-store.
    // @see_also check_limit, status
    // @since v0.6.0
    // @tags #http, #server, #security
    // @example too_many_requests(check_limit("k", "1/minute")) => Response { status: 429 } ~ "Return 429 with Retry-After"
    // @example too_many_requests() => Response { status: 429, headers: { "retry-after": "60" } } ~ "Without a result, Retry-After is 60"
    // @error TypeError ~ "too_many_requests() takes an optional check_limit result map" fix: "Pass the map from check_limit, or nothing"
    module.insert(
        "too_many_requests".to_string(),
        Value::NativeFunction {
            name: "too_many_requests".to_string(),
            arity: 0,
            max_arity: 1,
            requires: None,
            func: |args| {
                let int = |m: &HashMap<String, Value>, k: &str| match m.get(k) {
                    Some(Value::Int(n)) if *n >= 0 => Some(*n),
                    _ => None,
                };
                let mut headers = HashMap::new();
                headers.insert(
                    "content-type".to_string(),
                    Value::String("text/plain; charset=utf-8".to_string()),
                );
                headers.insert(
                    "cache-control".to_string(),
                    Value::String("no-store".to_string()),
                );
                let mut retry = 60;
                match args.first() {
                    None | Some(Value::Unit) => {}
                    Some(Value::Map(m)) => {
                        retry = int(m, "retry_after").unwrap_or(60).max(1);
                        for (key, header) in [
                            ("limit", "ratelimit-limit"),
                            ("remaining", "ratelimit-remaining"),
                            ("reset", "ratelimit-reset"),
                        ] {
                            if let Some(n) = int(m, key) {
                                headers.insert(header.to_string(), Value::String(n.to_string()));
                            }
                        }
                    }
                    Some(_) => {
                        return Err(IntentError::type_error(
                            "too_many_requests() takes an optional check_limit result map"
                                .to_string(),
                        ))
                    }
                }
                headers.insert("retry-after".to_string(), Value::String(retry.to_string()));
                Ok(create_response_value(
                    429,
                    headers,
                    "Too Many Requests\n".to_string(),
                ))
            },
        },
    );

    // @ntnt redirect
    // @module std/http/server
    // @signature redirect(url: String) -> Response
    // Create an HTTP 302 redirect response.
    //
    // Returns a Response map with status 302 and a `Location` header set to
    // the provided URL. The body is empty.
    //
    // WARNING: This function does NOT validate the URL. If user input flows into
    // this function, attackers can redirect users to malicious sites (open redirect).
    // Use `redirect_safe()` instead when the URL comes from user input.
    // @param url The URL to redirect the client to (absolute or relative path).
    // @returns A Response map with status 302, a Location header, and an empty body.
    // @see_also redirect_safe, text, html, json, status, response
    // @since v0.1.0
    // @tags #http, #server
    // @example redirect("/dashboard") => Response { status: 302, headers: { "location": "/dashboard" } } ~ "Redirect response"
    // @error TypeError ~ "redirect() requires a URL string" fix: "Pass a String URL as the argument"
    // @gotcha Does not validate URLs - use redirect_safe() for user-provided URLs
    module.insert(
        "redirect".to_string(),
        Value::NativeFunction {
            name: "redirect".to_string(),
            arity: 1,
            max_arity: 1,
            requires: None,
            func: |args| match &args[0] {
                Value::String(url) => {
                    let mut headers = HashMap::new();
                    headers.insert("location".to_string(), Value::String(url.clone()));
                    Ok(create_response_value(302, headers, String::new()))
                }
                _ => Err(IntentError::type_error(
                    "redirect() requires a URL string".to_string(),
                )),
            },
        },
    );

    // @ntnt redirect_safe
    // @module std/http/server
    // @signature redirect_safe(url: String, fallback?: String) -> Response
    // Create a safe HTTP 302 redirect response that prevents open redirect attacks.
    //
    // Only allows redirects to relative paths (e.g., /dashboard, ./page, ../back).
    // Rejects absolute URLs, protocol-relative URLs (//evil.com), and dangerous
    // schemes (javascript:, data:, etc.). If the URL is unsafe, redirects to the
    // fallback URL (default: "/").
    //
    // Use this function instead of `redirect()` when the URL comes from user input
    // (e.g., query parameters, form fields, database values).
    // @param url The URL to redirect to (must be a relative path for safety).
    // @param fallback Optional fallback URL if the provided URL is unsafe (default: "/").
    // @returns A Response map with status 302, a Location header, and an empty body.
    // @see_also redirect, text, html, json, status, response
    // @since v0.3.11
    // @tags #http, #server, #security
    // @example redirect_safe("/dashboard") => Response { status: 302, headers: { "location": "/dashboard" } } ~ "Safe relative redirect"
    // @example redirect_safe("https://evil.com") => Response { status: 302, headers: { "location": "/" } } ~ "Unsafe URL redirects to fallback"
    // @example redirect_safe("//evil.com/path", "/home") => Response { status: 302, headers: { "location": "/home" } } ~ "Protocol-relative URL rejected"
    // @error TypeError ~ "redirect_safe() requires a URL string" fix: "Pass a String URL as the first argument"
    module.insert(
        "redirect_safe".to_string(),
        Value::NativeFunction {
            name: "redirect_safe".to_string(),
            arity: 1,
            max_arity: 2,
            requires: None,
            func: |args| {
                if args.is_empty() || args.len() > 2 {
                    return Err(IntentError::type_error(
                        "redirect_safe() requires 1 or 2 arguments (url, optional fallback)"
                            .to_string(),
                    ));
                }

                let url = match &args[0] {
                    Value::String(s) => s.clone(),
                    _ => {
                        return Err(IntentError::type_error(
                            "redirect_safe() requires a URL string".to_string(),
                        ))
                    }
                };

                let fallback = if args.len() == 2 {
                    match &args[1] {
                        Value::String(s) => s.clone(),
                        _ => "/".to_string(),
                    }
                } else {
                    "/".to_string()
                };

                // Use the safe URL or fallback
                let safe_url = if is_safe_redirect_url(&url) {
                    url
                } else {
                    fallback
                };

                let mut headers = HashMap::new();
                headers.insert("location".to_string(), Value::String(safe_url));
                Ok(create_response_value(302, headers, String::new()))
            },
        },
    );

    // @ntnt not_found
    // @module std/http/server
    // @signature not_found() -> Response
    // Create an HTTP 404 Not Found response.
    //
    // Returns a Response map with status 404, Content-Type `text/plain; charset=utf-8`,
    // and body "Not Found". Takes no arguments.
    // @returns A Response map with status 404, text/plain content-type, and body "Not Found".
    // @see_also error, status, text, html, json, response
    // @since v0.1.0
    // @tags #http, #server
    // @example not_found() => Response { status: 404, body: "Not Found" } ~ "404 response"
    module.insert(
        "not_found".to_string(),
        Value::NativeFunction {
            name: "not_found".to_string(),
            arity: 0,
            max_arity: 1,
            requires: None,
            func: |_args| {
                let mut headers = HashMap::new();
                headers.insert(
                    "content-type".to_string(),
                    Value::String("text/plain; charset=utf-8".to_string()),
                );
                Ok(create_response_value(404, headers, "Not Found".to_string()))
            },
        },
    );

    // @ntnt error
    // @module std/http/server
    // @signature error(message: String) -> Response
    // Create an HTTP 500 Internal Server Error response.
    //
    // Returns a Response map with status 500, Content-Type `text/plain; charset=utf-8`,
    // and the provided message as the body.
    // @param message The error message to send as the response body.
    // @returns A Response map with status 500, text/plain content-type, and the error message body.
    // @see_also not_found, status, text, html, json, response
    // @since v0.1.0
    // @tags #http, #server
    // @example error("Something went wrong") => Response { status: 500, body: "Something went wrong" } ~ "500 error response"
    // @error TypeError ~ "error() requires a string" fix: "Pass a String message as the argument"
    module.insert(
        "error".to_string(),
        Value::NativeFunction {
            name: "error".to_string(),
            arity: 1,
            max_arity: 1,
            requires: None,
            func: |args| match &args[0] {
                Value::String(msg) => {
                    let mut headers = HashMap::new();
                    headers.insert(
                        "content-type".to_string(),
                        Value::String("text/plain; charset=utf-8".to_string()),
                    );
                    Ok(create_response_value(500, headers, msg.clone()))
                }
                _ => Err(IntentError::type_error(
                    "error() requires a string".to_string(),
                )),
            },
        },
    );

    // @ntnt static_file
    // @module std/http/server
    // @signature static_file(content: String, content_type: String, max_age?: Int) -> Response
    // Create a cacheable HTTP response for static assets.
    //
    // Returns a Response map with status 200, the specified Content-Type, and a
    // `Cache-Control: public, max-age=<seconds>` header. The optional `max_age`
    // parameter controls how long browsers cache the asset (defaults to 3600
    // seconds / 1 hour).
    // @param content The file content as a string.
    // @param content_type The MIME type for the Content-Type header (e.g., "text/css", "image/png").
    // @param max_age Optional cache duration in seconds (defaults to 3600).
    // @returns A Response map with status 200, the given content-type, and public cache-control headers.
    // @see_also text, html, json, response
    // @since v0.1.0
    // @tags #http, #server
    // @example static_file(css, "text/css") => Response { status: 200 } ~ "Static CSS with default 1h cache"
    // @example static_file(js, "application/javascript", 86400) => Response { status: 200 } ~ "Static JS with 24h cache"
    // @error TypeError ~ "static_file() requires 2-3 arguments (content, content_type, optional max_age)" fix: "Pass 2 or 3 arguments"
    // @error TypeError ~ "static_file() content must be a string" fix: "Ensure the first argument is a String"
    // @error TypeError ~ "static_file() content_type must be a string" fix: "Ensure the second argument is a String"
    // @error TypeError ~ "static_file() max_age must be an integer" fix: "Pass an Int as the third argument"
    module.insert("static_file".to_string(), Value::NativeFunction {
        name: "static_file".to_string(),
        arity: 2,
        max_arity: 3,
        requires: None,
        func: |args| {
            if args.len() < 2 || args.len() > 3 {
                return Err(IntentError::type_error(
                    "static_file() requires 2-3 arguments (content, content_type, optional max_age)".to_string()
                ));
            }

            let content = match &args[0] {
                Value::String(s) => s.clone(),
                _ => return Err(IntentError::type_error("static_file() content must be a string".to_string())),
            };

            let content_type = match &args[1] {
                Value::String(s) => s.clone(),
                _ => return Err(IntentError::type_error("static_file() content_type must be a string".to_string())),
            };

            let max_age = if args.len() == 3 {
                match &args[2] {
                    Value::Int(n) => *n,
                    _ => return Err(IntentError::type_error("static_file() max_age must be an integer".to_string())),
                }
            } else {
                3600 // Default 1 hour
            };

            let mut headers = HashMap::new();
            headers.insert(
                "content-type".to_string(),
                Value::String(content_type),
            );
            headers.insert(
                "cache-control".to_string(),
                Value::String(format!("public, max-age={}", max_age)),
            );
            Ok(create_response_value(200, headers, content))
        },
    });

    // @ntnt response
    // @module std/http/server
    // @signature response(status: Int, headers: Map<String, String>, body: String) -> Response
    // Create a fully custom HTTP response.
    //
    // Provides complete control over status code, headers, and body. Header keys
    // are lowercased automatically. Use this when the convenience builders
    // (text, html, json) do not offer enough flexibility.
    // @param status The HTTP status code.
    // @param headers A Map of header names to header values.
    // @param body The response body string.
    // @returns A Response map with the given status, headers (lowercased keys), and body.
    // @see_also text, html, json, status, redirect, static_file
    // @since v0.1.0
    // @tags #http, #server
    // @example response(200, map { "X-Custom": "value" }, "OK") => Response { status: 200 } ~ "Custom response"
    // @error TypeError ~ "response() status must be an integer" fix: "Pass an Int as the first argument"
    // @error TypeError ~ "response() headers must be a map" fix: "Pass a Map as the second argument"
    // @error TypeError ~ "response() body must be a string" fix: "Pass a String as the third argument"
    module.insert(
        "response".to_string(),
        Value::NativeFunction {
            name: "response".to_string(),
            arity: 3,
            max_arity: 3,
            requires: None,
            func: |args| {
                let status = match &args[0] {
                    Value::Int(code) => *code,
                    _ => {
                        return Err(IntentError::type_error(
                            "response() status must be an integer".to_string(),
                        ))
                    }
                };

                let custom_headers = match &args[1] {
                    Value::Map(map) => map.clone(),
                    _ => {
                        return Err(IntentError::type_error(
                            "response() headers must be a map".to_string(),
                        ))
                    }
                };

                let body = match &args[2] {
                    Value::String(s) => s.clone(),
                    _ => {
                        return Err(IntentError::type_error(
                            "response() body must be a string".to_string(),
                        ))
                    }
                };

                let mut headers = HashMap::new();
                for (key, value) in custom_headers {
                    headers.insert(key.to_lowercase(), value);
                }

                Ok(create_response_value(status, headers, body))
            },
        },
    );

    // @ntnt parse_json
    // @module std/http/server
    // @signature parse_json(req: Request | String) -> Result<Map<String, Any>, String>
    // Parse a request body (or raw string) as JSON.
    //
    // Accepts either a Request map (extracts the `body` field) or a plain String.
    // Returns a Result enum: `Ok(value)` on success with the parsed data, or
    // `Err(message)` if the JSON is malformed. JSON null values become None.
    // @param req A Request map with a `body` field, or a raw JSON string.
    // @returns Result<Map<String, Any>, String> -- Ok with parsed value, or Err with parse error message.
    // @see_also json, parse_form
    // @since v0.1.0
    // @tags #http, #server
    // @example parse_json("{\"key\": \"value\"}") => Ok(map { "key": "value" }) ~ "Parse JSON string"
    // @example parse_json("not json") => Err("expected ...") ~ "Returns Err on invalid JSON"
    // @gotcha JSON null values are parsed as None (not Unit), matching std/json behavior
    // @error TypeError ~ "parse_json() requires a request with body" fix: "Pass a Request map that contains a body field"
    // @error TypeError ~ "parse_json() requires a request map or body string" fix: "Pass a Request map or a String"
    module.insert(
        "parse_json".to_string(),
        Value::NativeFunction {
            name: "parse_json".to_string(),
            arity: 1,
            max_arity: 1,
            requires: None,
            func: |args| {
                let body = match &args[0] {
                    Value::Map(map) => match map.get("body") {
                        Some(Value::String(b)) => b.clone(),
                        _ => {
                            return Err(IntentError::type_error(
                                "parse_json() requires a request with body".to_string(),
                            ))
                        }
                    },
                    Value::String(s) => s.clone(),
                    _ => {
                        return Err(IntentError::type_error(
                            "parse_json() requires a request map or body string".to_string(),
                        ))
                    }
                };

                match serde_json::from_str::<serde_json::Value>(&body) {
                    Ok(json_val) => {
                        let intent_val = json_to_intent_value(&json_val);
                        Ok(Value::ok(intent_val))
                    }
                    Err(e) => Ok(Value::err(Value::String(e.to_string()))),
                }
            },
        },
    );

    // @ntnt parse_form
    // @module std/http/server
    // @signature parse_form(req: Request | String) -> Map<String, String>
    // Parse a request body (or raw string) as URL-encoded form data.
    //
    // Accepts either a Request map (extracts the `body` field) or a plain String.
    // Splits the body on `&` and `=` to produce key-value pairs. Keys and values
    // are URL-decoded automatically. Keys without a value are mapped to an empty
    // string.
    // @param req A Request map with a `body` field, or a raw URL-encoded form string.
    // @returns A Map<String, String> of decoded form field names to values.
    // @see_also parse_json, json
    // @since v0.1.0
    // @tags #http, #server
    // @example parse_form("name=Alice&age=30") => map { "name": "Alice", "age": "30" } ~ "Parse form data"
    // @example parse_form("q=hello+world") => map { "q": "hello world" } ~ "URL-decoded values"
    // @error TypeError ~ "parse_form() requires a request with body" fix: "Pass a Request map that contains a body field"
    // @error TypeError ~ "parse_form() requires a request map or body string" fix: "Pass a Request map or a String"
    module.insert(
        "parse_form".to_string(),
        Value::NativeFunction {
            name: "parse_form".to_string(),
            arity: 1,
            max_arity: 1,
            requires: None,
            func: |args| {
                let body = match &args[0] {
                    Value::Map(map) => match map.get("body") {
                        Some(Value::String(b)) => b.clone(),
                        _ => {
                            return Err(IntentError::type_error(
                                "parse_form() requires a request with body".to_string(),
                            ))
                        }
                    },
                    Value::String(s) => s.clone(),
                    _ => {
                        return Err(IntentError::type_error(
                            "parse_form() requires a request map or body string".to_string(),
                        ))
                    }
                };

                let mut form_data: HashMap<String, Value> = HashMap::new();
                for pair in body.split('&') {
                    if pair.is_empty() {
                        continue;
                    }
                    if let Some((key, value)) = pair.split_once('=') {
                        // URL decode the key and value (+ means space in form data)
                        let decoded_key = urlencoding::decode(&key.replace('+', " "))
                            .unwrap_or_else(|_| key.into())
                            .to_string();
                        let decoded_value = urlencoding::decode(&value.replace('+', " "))
                            .unwrap_or_else(|_| value.into())
                            .to_string();
                        form_data.insert(decoded_key, Value::String(decoded_value));
                    } else {
                        // Key with no value
                        let decoded_key = urlencoding::decode(&pair.replace('+', " "))
                            .unwrap_or_else(|_| pair.into())
                            .to_string();
                        form_data.insert(decoded_key, Value::String(String::new()));
                    }
                }
                Ok(Value::Map(form_data))
            },
        },
    );

    // Note: new_server, get, post, put, delete, patch, and listen are handled
    // specially in the interpreter because they need access to interpreter state

    // ============================================================================
    // Cookie Management Functions
    // ============================================================================

    // @ntnt set_cookie
    // @module std/http/server
    // @signature set_cookie(name: String, value: String, options?: Map) -> String
    // Build a Set-Cookie header value string.
    //
    // Constructs a properly formatted Set-Cookie header value with the given
    // name, value, and optional attributes. The returned string can be used
    // as a header value directly or with the `with_cookie` helper.
    //
    // Options map supports:
    // - `path` (String): Cookie path scope (default: "/")
    // - `domain` (String): Cookie domain scope
    // - `max_age` (Int): Max age in seconds
    // - `secure` (Bool): Only send over HTTPS
    // - `http_only` (Bool): Not accessible via JavaScript
    // - `same_site` (String): "Strict", "Lax", or "None"
    // - `expires` (String): Expiration date (RFC 7231 format)
    // - `partitioned` (Bool): CHIPS partitioned cookie
    // @param name The cookie name.
    // @param value The cookie value.
    // @param options Optional map of cookie attributes.
    // @returns A Set-Cookie header value string.
    // @see_also get_cookie, get_cookies, delete_cookie, with_cookie
    // @since v0.3.11
    // @tags #http, #server, #cookies
    // @example set_cookie("session", "abc123") => "session=abc123; Path=/" ~ "Basic cookie"
    // @example set_cookie("token", "xyz", map { "http_only": true, "secure": true }) => "token=xyz; Path=/; HttpOnly; Secure" ~ "Secure cookie"
    // @error TypeError ~ "set_cookie() requires 2 or 3 arguments" fix: "Pass name, value, and optional options map"
    module.insert(
        "set_cookie".to_string(),
        Value::NativeFunction {
            name: "set_cookie".to_string(),
            arity: 2,
            max_arity: 3,
            requires: None,
            func: |args| {
                if args.len() < 2 || args.len() > 3 {
                    return Err(IntentError::type_error(
                        "set_cookie() requires 2 or 3 arguments (name, value, optional options)"
                            .to_string(),
                    ));
                }

                let name = match &args[0] {
                    Value::String(s) => s.clone(),
                    _ => {
                        return Err(IntentError::type_error(
                            "set_cookie() name must be a string".to_string(),
                        ))
                    }
                };

                // Validate cookie name (RFC 6265)
                if !is_valid_cookie_name(&name) {
                    return Err(IntentError::type_error(
                        "set_cookie() name contains invalid characters (must be alphanumeric, -, _, or .)".to_string(),
                    ));
                }

                let value = match &args[1] {
                    Value::String(s) => s.clone(),
                    _ => {
                        return Err(IntentError::type_error(
                            "set_cookie() value must be a string".to_string(),
                        ))
                    }
                };

                let options = if args.len() == 3 {
                    match &args[2] {
                        Value::Map(m) => m.clone(),
                        _ => {
                            return Err(IntentError::type_error(
                                "set_cookie() options must be a map".to_string(),
                            ))
                        }
                    }
                } else {
                    HashMap::new()
                };

                let cookie_str = build_cookie_string(&name, &value, &options);
                Ok(Value::String(cookie_str))
            },
        },
    );

    // @ntnt get_cookie
    // @module std/http/server
    // @signature get_cookie(req: Request, name: String) -> Option<String>
    // Get a specific cookie value from a request.
    //
    // Parses the request's Cookie header and returns the value of the named
    // cookie wrapped in Some, or None if the cookie is not present.
    // @param req The Request map containing headers.
    // @param name The name of the cookie to retrieve.
    // @returns Some(value) if the cookie exists, None otherwise.
    // @see_also get_cookies, set_cookie, with_cookie
    // @since v0.3.11
    // @tags #http, #server, #cookies
    // @example get_cookie(req, "session") => Some("abc123") ~ "Get existing cookie"
    // @example get_cookie(req, "missing") => None ~ "Cookie not found"
    // @error TypeError ~ "get_cookie() requires a request map and cookie name" fix: "Pass a Request and String"
    module.insert(
        "get_cookie".to_string(),
        Value::NativeFunction {
            name: "get_cookie".to_string(),
            arity: 2,
            max_arity: 2,
            requires: None,
            func: |args| {
                let headers = match &args[0] {
                    Value::Map(map) => match map.get("headers") {
                        Some(Value::Map(h)) => h.clone(),
                        _ => HashMap::new(),
                    },
                    _ => {
                        return Err(IntentError::type_error(
                            "get_cookie() requires a request map".to_string(),
                        ))
                    }
                };

                let name = match &args[1] {
                    Value::String(s) => s.clone(),
                    _ => {
                        return Err(IntentError::type_error(
                            "get_cookie() name must be a string".to_string(),
                        ))
                    }
                };

                // Get cookie header (case-insensitive)
                let cookie_header = headers
                    .iter()
                    .find(|(k, _)| k.to_lowercase() == "cookie")
                    .and_then(|(_, v)| {
                        if let Value::String(s) = v {
                            Some(s.clone())
                        } else {
                            None
                        }
                    });

                match cookie_header {
                    Some(header) => {
                        let cookies = parse_cookie_header(&header);
                        match cookies.get(&name) {
                            Some(value) => Ok(Value::some(Value::String(value.clone()))),
                            None => Ok(Value::none()),
                        }
                    }
                    None => Ok(Value::none()),
                }
            },
        },
    );

    // @ntnt get_cookies
    // @module std/http/server
    // @signature get_cookies(req: Request) -> Map<String, String>
    // Get all cookies from a request as a map.
    //
    // Parses the request's Cookie header and returns all cookie name-value
    // pairs as a Map. Returns an empty map if no cookies are present.
    // @param req The Request map containing headers.
    // @returns A Map<String, String> of cookie names to values.
    // @see_also get_cookie, set_cookie, with_cookie
    // @since v0.3.11
    // @tags #http, #server, #cookies
    // @example get_cookies(req) => map { "session": "abc", "theme": "dark" } ~ "All cookies"
    // @error TypeError ~ "get_cookies() requires a request map" fix: "Pass a Request map"
    module.insert(
        "get_cookies".to_string(),
        Value::NativeFunction {
            name: "get_cookies".to_string(),
            arity: 1,
            max_arity: 1,
            requires: None,
            func: |args| {
                let headers = match &args[0] {
                    Value::Map(map) => match map.get("headers") {
                        Some(Value::Map(h)) => h.clone(),
                        _ => HashMap::new(),
                    },
                    _ => {
                        return Err(IntentError::type_error(
                            "get_cookies() requires a request map".to_string(),
                        ))
                    }
                };

                // Get cookie header (case-insensitive)
                let cookie_header = headers
                    .iter()
                    .find(|(k, _)| k.to_lowercase() == "cookie")
                    .and_then(|(_, v)| {
                        if let Value::String(s) = v {
                            Some(s.clone())
                        } else {
                            None
                        }
                    });

                let cookies: HashMap<String, Value> = match cookie_header {
                    Some(header) => parse_cookie_header(&header)
                        .into_iter()
                        .map(|(k, v)| (k, Value::String(v)))
                        .collect(),
                    None => HashMap::new(),
                };

                Ok(Value::Map(cookies))
            },
        },
    );

    // @ntnt delete_cookie
    // @module std/http/server
    // @signature delete_cookie(name: String, options?: Map) -> String
    // Build a Set-Cookie header value that deletes a cookie.
    //
    // Returns a Set-Cookie header string with Max-Age=0 to instruct the browser
    // to delete the cookie. The options map can specify `path` and `domain` to
    // ensure the correct cookie is deleted.
    // @param name The name of the cookie to delete.
    // @param options Optional map with `path` and `domain` to match the original cookie.
    // @returns A Set-Cookie header value string that deletes the cookie.
    // @see_also set_cookie, with_cookie
    // @since v0.3.11
    // @tags #http, #server, #cookies
    // @example delete_cookie("session") => "session=; Path=/; Max-Age=0" ~ "Delete cookie"
    // @error TypeError ~ "delete_cookie() requires 1 or 2 arguments" fix: "Pass cookie name and optional options"
    module.insert(
        "delete_cookie".to_string(),
        Value::NativeFunction {
            name: "delete_cookie".to_string(),
            arity: 1,
            max_arity: 2,
            requires: None,
            func: |args| {
                if args.is_empty() || args.len() > 2 {
                    return Err(IntentError::type_error(
                        "delete_cookie() requires 1 or 2 arguments (name, optional options)"
                            .to_string(),
                    ));
                }

                let name = match &args[0] {
                    Value::String(s) => s.clone(),
                    _ => {
                        return Err(IntentError::type_error(
                            "delete_cookie() name must be a string".to_string(),
                        ))
                    }
                };

                let mut options = if args.len() == 2 {
                    match &args[1] {
                        Value::Map(m) => m.clone(),
                        _ => {
                            return Err(IntentError::type_error(
                                "delete_cookie() options must be a map".to_string(),
                            ))
                        }
                    }
                } else {
                    HashMap::new()
                };

                // Set max_age to 0 to delete the cookie
                options.insert("max_age".to_string(), Value::Int(0));

                let cookie_str = build_cookie_string(&name, "", &options);
                Ok(Value::String(cookie_str))
            },
        },
    );

    // @ntnt with_cookie
    // @module std/http/server
    // @signature with_cookie(response: Response, name: String, value: String, options?: Map) -> Response
    // Add a Set-Cookie header to a response.
    //
    // Returns a new Response with the Set-Cookie header added. If the response
    // already has Set-Cookie headers, the new cookie is appended (using an array
    // for multiple Set-Cookie headers). This is the ergonomic way to set cookies
    // without manually building headers.
    // @param response The Response map to add the cookie to.
    // @param name The cookie name.
    // @param value The cookie value.
    // @param options Optional map of cookie attributes (same as set_cookie).
    // @returns A new Response map with the Set-Cookie header added.
    // @see_also set_cookie, delete_cookie, get_cookie
    // @since v0.3.11
    // @tags #http, #server, #cookies
    // @example with_cookie(json(data), "session", "abc123") ~ "Add cookie to JSON response"
    // @example with_cookie(html(page), "theme", "dark", map { "max_age": 86400 }) ~ "Cookie with options"
    // @error TypeError ~ "with_cookie() requires 3 or 4 arguments" fix: "Pass response, name, value, and optional options"
    module.insert(
        "with_cookie".to_string(),
        Value::NativeFunction {
            name: "with_cookie".to_string(),
            arity: 3,
            max_arity: 4,
            requires: None,
            func: |args| {
                if args.len() < 3 || args.len() > 4 {
                    return Err(IntentError::type_error(
                        "with_cookie() requires 3 or 4 arguments (response, name, value, optional options)"
                            .to_string(),
                    ));
                }

                let mut response = match &args[0] {
                    Value::Map(m) => m.clone(),
                    _ => {
                        return Err(IntentError::type_error(
                            "with_cookie() response must be a map".to_string(),
                        ))
                    }
                };

                let name = match &args[1] {
                    Value::String(s) => s.clone(),
                    _ => {
                        return Err(IntentError::type_error(
                            "with_cookie() name must be a string".to_string(),
                        ))
                    }
                };

                let value = match &args[2] {
                    Value::String(s) => s.clone(),
                    _ => {
                        return Err(IntentError::type_error(
                            "with_cookie() value must be a string".to_string(),
                        ))
                    }
                };

                let options = if args.len() == 4 {
                    match &args[3] {
                        Value::Map(m) => m.clone(),
                        _ => {
                            return Err(IntentError::type_error(
                                "with_cookie() options must be a map".to_string(),
                            ))
                        }
                    }
                } else {
                    HashMap::new()
                };

                let cookie_str = build_cookie_string(&name, &value, &options);

                // Get or create headers map
                let mut headers = match response.get("headers") {
                    Some(Value::Map(h)) => h.clone(),
                    _ => HashMap::new(),
                };

                // Handle existing set-cookie header (may need to convert to array)
                let set_cookie_key = "set-cookie".to_string();
                match headers.get(&set_cookie_key) {
                    Some(Value::Array(arr)) => {
                        // Already an array, append to it
                        let mut new_arr = arr.clone();
                        new_arr.push(Value::String(cookie_str));
                        headers.insert(set_cookie_key, Value::Array(new_arr));
                    }
                    Some(Value::String(existing)) => {
                        // Convert single value to array
                        headers.insert(
                            set_cookie_key,
                            Value::array(vec![
                                Value::String(existing.clone()),
                                Value::String(cookie_str),
                            ]),
                        );
                    }
                    _ => {
                        // No existing cookie, just set as string
                        headers.insert(set_cookie_key, Value::String(cookie_str));
                    }
                }

                response.insert("headers".to_string(), Value::Map(headers));
                Ok(Value::Map(response))
            },
        },
    );

    // ============================================================================
    // Multipart Form Parsing Functions
    // ============================================================================

    // @ntnt parse_multipart
    // @module std/http/server
    // @signature parse_multipart(req: Request) -> Result<Map<String, Any>, String>
    // Parse a multipart/form-data request body.
    //
    // Extracts fields and files from a multipart request. Text fields are returned
    // as String values. File fields are returned as Maps with: `filename` (String),
    // `content_type` (String), `size` (Int), `data_bytes` (Array<Int>), and
    // `data` (String - best-effort text compatibility field).
    //
    // Binary file data is parsed from raw request bytes when available. Runtime
    // Request maps populate `body_bytes` for multipart/form-data requests and use
    // an empty array for other content types to avoid unnecessary memory overhead.
    // Use `save_upload()` to write `data_bytes` directly to disk without UTF-8 loss.
    // @param req The Request map with Content-Type header and body/body_bytes.
    // @returns Ok(Map) with field names as keys, or Err(String) on parse failure.
    // @see_also save_upload, parse_form
    // @since v0.3.11
    // @tags #http, #server, #file-upload
    // @example
    //   let fields = parse_multipart(req)?
    //   let name = fields["name"]
    //   let file = fields["document"]
    //   print("Uploaded: #{file[\"filename\"]}, #{file[\"size\"]} bytes")
    // @error TypeError ~ "parse_multipart() requires a request map" fix: "Pass a Request map"
    // @error ParseError ~ "Invalid multipart boundary" fix: "Ensure Content-Type header includes boundary"
    module.insert(
        "parse_multipart".to_string(),
        Value::NativeFunction {
            name: "parse_multipart".to_string(),
            arity: 1,
            max_arity: 1,
            requires: None,
            func: |args| {
                let (content_type, body) = match &args[0] {
                    Value::Map(map) => {
                        let body = match map.get("body_bytes") {
                            Some(value) => match value_array_to_bytes(value, "body_bytes") {
                                Ok(bytes) => {
                                    // Compatibility for tests/manual maps that include an empty
                                    // body_bytes field but still carry the body as a String.
                                    if bytes.is_empty() {
                                        match map.get("body") {
                                            Some(Value::String(b)) if !b.is_empty() => {
                                                Cow::Borrowed(b.as_bytes())
                                            }
                                            _ => bytes,
                                        }
                                    } else {
                                        bytes
                                    }
                                }
                                Err(e) => return Ok(Value::err(Value::String(e))),
                            },
                            None => match map.get("body") {
                                Some(Value::String(b)) => Cow::Borrowed(b.as_bytes()),
                                _ => {
                                    return Ok(Value::err(Value::String(
                                        "Request has no body".to_string(),
                                    )))
                                }
                            },
                        };

                        let content_type = match map.get("headers") {
                            Some(Value::Map(headers)) => {
                                // Look for content-type header (case-insensitive)
                                headers
                                    .iter()
                                    .find(|(k, _)| k.to_lowercase() == "content-type")
                                    .and_then(|(_, v)| {
                                        if let Value::String(s) = v {
                                            Some(s.clone())
                                        } else {
                                            None
                                        }
                                    })
                                    .unwrap_or_default()
                            }
                            _ => String::new(),
                        };

                        (content_type, body)
                    }
                    _ => {
                        return Err(IntentError::type_error(
                            "parse_multipart() requires a request map".to_string(),
                        ))
                    }
                };

                // Extract boundary from Content-Type
                let boundary = content_type.split(';').find_map(|part| {
                    let trimmed = part.trim();
                    if trimmed.starts_with("boundary=") {
                        Some(
                            trimmed
                                .trim_start_matches("boundary=")
                                .trim_matches('"')
                                .to_string(),
                        )
                    } else {
                        None
                    }
                });

                let boundary = match boundary {
                    Some(b) => b,
                    None => {
                        return Ok(Value::err(Value::String(
                            "Invalid multipart: no boundary found in Content-Type".to_string(),
                        )))
                    }
                };

                // Parse multipart body
                match parse_multipart_body(&body, &boundary) {
                    Ok(fields) => Ok(Value::ok(Value::Map(fields))),
                    Err(e) => Ok(Value::err(Value::String(e))),
                }
            },
        },
    );

    // @ntnt save_upload
    // @module std/http/server
    // @signature save_upload(file_field: Map, path: String) -> Result<Int, String>
    // Save an uploaded file to disk.
    //
    // Writes the file data from a parsed multipart field to the specified path.
    // Returns the number of bytes written on success. Parent directories are
    // created automatically if they don't exist.
    //
    // Security: Paths are validated to prevent directory traversal attacks.
    // Relative paths are resolved from the current working directory.
    // Paths containing `..` are rejected for security.
    // @param file_field The file field Map from parse_multipart() with `data_bytes` (or legacy `data`).
    // @param path The filesystem path to save the file to (relative or absolute).
    // @returns Ok(Int) bytes written, or Err(String) on failure.
    // @see_also parse_multipart
    // @since v0.3.11
    // @tags #http, #server, #file-upload, #filesystem
    // @example save_upload(fields["photo"], "uploads/photo.jpg") => Ok(1024) ~ "Save to relative path"
    // @error TypeError ~ "save_upload() requires a file map and path" fix: "Pass a file field and String path"
    // @error SecurityError ~ "Path traversal not allowed" fix: "Use a path without '..' components"
    module.insert(
        "save_upload".to_string(),
        Value::NativeFunction {
            name: "save_upload".to_string(),
            arity: 2,
            max_arity: 2,
            requires: None,
            func: |args| {
                let data = match &args[0] {
                    Value::Map(map) => match map.get("data_bytes") {
                        Some(value) => match value_array_to_bytes(value, "data_bytes") {
                            Ok(bytes) => bytes,
                            Err(e) => return Ok(Value::err(Value::String(e))),
                        },
                        None => match map.get("data") {
                            Some(Value::String(d)) => Cow::Borrowed(d.as_bytes()),
                            _ => {
                                return Ok(Value::err(Value::String(
                                    "File field has no data".to_string(),
                                )))
                            }
                        },
                    },
                    _ => {
                        return Err(IntentError::type_error(
                            "save_upload() first argument must be a file map".to_string(),
                        ))
                    }
                };

                let path = match &args[1] {
                    Value::String(p) => p.clone(),
                    _ => {
                        return Err(IntentError::type_error(
                            "save_upload() second argument must be a path string".to_string(),
                        ))
                    }
                };

                // Security: Validate path to prevent directory traversal
                if let Err(e) = validate_upload_path(&path) {
                    return Ok(Value::err(Value::String(e)));
                }

                // Create parent directories if they don't exist (convenience)
                let path_obj = std::path::Path::new(&path);
                if let Some(parent) = path_obj.parent() {
                    if !parent.as_os_str().is_empty() {
                        if let Err(e) = std::fs::create_dir_all(parent) {
                            return Ok(Value::err(Value::String(format!(
                                "Failed to create directory: {}",
                                e
                            ))));
                        }
                    }
                }

                // Write file to disk
                match std::fs::write(&path, &data) {
                    Ok(()) => Ok(Value::ok(Value::Int(data.len() as i64))),
                    Err(e) => Ok(Value::err(Value::String(format!(
                        "Failed to save file: {}",
                        e
                    )))),
                }
            },
        },
    );

    // @ntnt on_error
    // @module std/http/server
    // @signature on_error(handler: fn(req: Request, error: String) -> Response) -> Unit
    // Register a global error handler for HTTP route handlers.
    //
    // When a route handler throws an unhandled error, the registered callback
    // is called with the request and error message instead of returning the
    // default 500 error page. If the callback itself errors, falls back to
    // the default error response.
    // @param handler A function that receives (request, error_message) and returns a Response.
    // @returns Unit
    // @see_also on_shutdown
    // @since v0.4.0
    // @tags #http, #server
    // @example on_error(fn(req, err) { html(template("views/error.html", map { "message": "Something went wrong" })) }) ~ "Custom error page (use templates to avoid XSS)"
    // @gotcha The handler is called on the interpreter thread; if it errors, the default error page is shown
    module.insert(
        "on_error".to_string(),
        Value::NativeFunction {
            name: "on_error".to_string(),
            arity: 1,
            max_arity: 1,
            requires: None,
            func: |_args| {
                // Actual implementation is in the interpreter's special handling
                // This placeholder exists for import resolution
                Ok(Value::Unit)
            },
        },
    );

    module
}

fn is_multipart_content_type(content_type: &str) -> bool {
    content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .eq_ignore_ascii_case("multipart/form-data")
}

/// Parse a multipart/form-data body into fields
fn parse_multipart_body(
    body: &[u8],
    boundary: &str,
) -> std::result::Result<HashMap<String, Value>, String> {
    let mut fields = HashMap::new();
    let delimiter = format!("--{}", boundary).into_bytes();

    if delimiter.len() <= 2 {
        return Err("Invalid multipart boundary".to_string());
    }

    let delimiter_table = build_kmp_table(&delimiter);
    let mut boundary_pos = match find_multipart_boundary(body, &delimiter, &delimiter_table, 0) {
        Some(pos) => pos,
        None => return Ok(fields),
    };

    loop {
        let mut part_start = boundary_pos + delimiter.len();

        // Final boundary: --boundary--
        if body.get(part_start..part_start + 2) == Some(b"--") {
            break;
        }

        // Each part starts after the boundary line ending.
        if body.get(part_start..part_start + 2) == Some(b"\r\n") {
            part_start += 2;
        } else if body.get(part_start) == Some(&b'\n') {
            part_start += 1;
        } else {
            return Err("Invalid multipart boundary framing".to_string());
        }

        let next_boundary =
            match find_multipart_boundary(body, &delimiter, &delimiter_table, part_start) {
                Some(pos) => pos,
                None => break,
            };
        let mut part_end = next_boundary;

        // The CRLF immediately before the next boundary is framing, not file data.
        if part_end >= part_start + 2 && &body[part_end - 2..part_end] == b"\r\n" {
            part_end -= 2;
        } else if part_end > part_start && body[part_end - 1] == b'\n' {
            part_end -= 1;
        }

        parse_multipart_part(&body[part_start..part_end], &mut fields)?;
        boundary_pos = next_boundary;
    }

    Ok(fields)
}

fn parse_multipart_part(
    part: &[u8],
    fields: &mut HashMap<String, Value>,
) -> std::result::Result<(), String> {
    let (headers_section, content) = if let Some(pos) = find_subslice(part, b"\r\n\r\n") {
        (&part[..pos], &part[pos + 4..])
    } else if let Some(pos) = find_subslice(part, b"\n\n") {
        (&part[..pos], &part[pos + 2..])
    } else {
        return Ok(());
    };

    let headers_text = String::from_utf8_lossy(headers_section);
    let mut name: Option<String> = None;
    let mut filename: Option<String> = None;
    let mut content_type: Option<String> = None;

    for line in headers_text.lines() {
        let line = line.trim();
        if line.to_lowercase().starts_with("content-disposition:") {
            let disposition = &line["content-disposition:".len()..];
            for part in disposition.split(';') {
                let part = part.trim();
                if let Some(value) = part.strip_prefix("name=") {
                    name = Some(value.trim_matches('"').to_string());
                } else if let Some(value) = part.strip_prefix("filename=") {
                    let raw_filename = value.trim_matches('"');
                    filename = Some(sanitize_filename(raw_filename));
                }
            }
        } else if line.to_lowercase().starts_with("content-type:") {
            content_type = Some(line["content-type:".len()..].trim().to_string());
        }
    }

    if let Some(field_name) = name {
        if let Some(fname) = filename {
            let mut file_map = HashMap::new();
            file_map.insert("filename".to_string(), Value::String(fname));
            file_map.insert(
                "content_type".to_string(),
                Value::String(
                    content_type.unwrap_or_else(|| "application/octet-stream".to_string()),
                ),
            );
            file_map.insert("size".to_string(), Value::Int(content.len() as i64));
            file_map.insert("data_bytes".to_string(), bytes_to_value_array(content));
            file_map.insert(
                "data".to_string(),
                Value::String(String::from_utf8_lossy(content).to_string()),
            );
            fields.insert(field_name, Value::Map(file_map));
        } else {
            fields.insert(
                field_name,
                Value::String(String::from_utf8_lossy(content).to_string()),
            );
        }
    }

    Ok(())
}

fn find_multipart_boundary(
    body: &[u8],
    delimiter: &[u8],
    delimiter_table: &[usize],
    from: usize,
) -> Option<usize> {
    let mut search_from = from;
    while let Some(pos) = find_subslice_from(body, delimiter, delimiter_table, search_from) {
        if is_multipart_boundary_at(body, delimiter, pos) {
            return Some(pos);
        }
        search_from = pos + 1;
    }
    None
}

fn is_multipart_boundary_at(body: &[u8], delimiter: &[u8], pos: usize) -> bool {
    // Boundaries are delimiter lines: the first starts at byte 0, subsequent
    // ones are preceded by LF (normally CRLF). A raw "--boundary" inside file
    // content without line framing is just data.
    if pos != 0 && body.get(pos.wrapping_sub(1)) != Some(&b'\n') {
        return false;
    }

    let after = pos + delimiter.len();
    body.get(after..after + 2) == Some(b"--")
        || body.get(after..after + 2) == Some(b"\r\n")
        || body.get(after) == Some(&b'\n')
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    let table = build_kmp_table(needle);
    find_subslice_from(haystack, needle, &table, 0)
}

fn find_subslice_from(
    haystack: &[u8],
    needle: &[u8],
    table: &[usize],
    from: usize,
) -> Option<usize> {
    if needle.is_empty() {
        return Some(from.min(haystack.len()));
    }
    if from >= haystack.len() {
        return None;
    }

    let mut matched = 0usize;
    for (index, byte) in haystack.iter().enumerate().skip(from) {
        while matched > 0 && *byte != needle[matched] {
            matched = table[matched - 1];
        }
        if *byte == needle[matched] {
            matched += 1;
            if matched == needle.len() {
                return Some(index + 1 - matched);
            }
        }
    }
    None
}

fn build_kmp_table(needle: &[u8]) -> Vec<usize> {
    let mut table = vec![0; needle.len()];
    let mut prefix_len = 0usize;
    for index in 1..needle.len() {
        while prefix_len > 0 && needle[index] != needle[prefix_len] {
            prefix_len = table[prefix_len - 1];
        }
        if needle[index] == needle[prefix_len] {
            prefix_len += 1;
            table[index] = prefix_len;
        }
    }
    table
}

fn bytes_to_value_array(bytes: &[u8]) -> Value {
    Value::byte_array(bytes.to_vec())
}

fn value_array_to_bytes<'a>(
    value: &'a Value,
    key: &str,
) -> std::result::Result<Cow<'a, [u8]>, String> {
    if let Some(bytes) = value.as_packed_bytes() {
        return Ok(Cow::Borrowed(bytes));
    }
    match value {
        Value::Array(items) => items
            .iter()
            .enumerate()
            .map(|(index, item)| match item {
                Value::Int(n) if (0..=255).contains(n) => Ok(*n as u8),
                Value::Int(n) => Err(format!("{}[{}] byte {} is outside 0..255", key, index, n)),
                other => Err(format!(
                    "{}[{}] must be an Int byte, got {:?}",
                    key, index, other
                )),
            })
            .collect::<std::result::Result<Vec<u8>, _>>()
            .map(Cow::Owned),
        other => Err(format!("{} must be Array<Int>, got {:?}", key, other)),
    }
}

/// Validate an upload path to prevent directory traversal attacks
/// Returns Ok(()) if the path is safe, Err(message) if not
fn validate_upload_path(path: &str) -> std::result::Result<(), String> {
    // Reject empty paths
    if path.is_empty() {
        return Err("Path cannot be empty".to_string());
    }

    // Reject paths containing ".." (directory traversal)
    // Check both raw string and normalized path components
    if path.contains("..") {
        return Err("Path traversal ('..') not allowed for security".to_string());
    }

    // Reject null bytes (could truncate path in some systems)
    if path.contains('\0') {
        return Err("Path contains null byte".to_string());
    }

    // Normalize the path and check for traversal attempts
    let path_obj = std::path::Path::new(path);
    for component in path_obj.components() {
        if component == std::path::Component::ParentDir {
            return Err("Path traversal ('..') not allowed for security".to_string());
        }
    }

    Ok(())
}

/// Sanitize a filename from multipart upload
/// Removes path components and dangerous characters for security
fn sanitize_filename(filename: &str) -> String {
    // Extract just the filename (no path components)
    let name = std::path::Path::new(filename)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(filename);

    // Remove null bytes and other dangerous characters
    let sanitized: String = name
        .chars()
        .filter(|&c| {
            c != '\0'
                && c != '/'
                && c != '\\'
                && c != ':'
                && c != '*'
                && c != '?'
                && c != '"'
                && c != '<'
                && c != '>'
                && c != '|'
        })
        .collect();

    // If empty after sanitization, use a default name
    if sanitized.is_empty() || sanitized == "." || sanitized == ".." {
        "unnamed_file".to_string()
    } else {
        sanitized
    }
}

/// Validate a cookie name per RFC 6265
/// Cookie names must be tokens: no CTLs, spaces, or separators
fn is_valid_cookie_name(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    // RFC 6265 token: exclude CTLs (0-31, 127) and separators
    const SEPARATORS: &[char] = &[
        '(', ')', '<', '>', '@', ',', ';', ':', '\\', '"', '/', '[', ']', '?', '=', '{', '}', ' ',
        '\t',
    ];
    name.chars().all(|c| {
        let code = c as u32;
        code > 31 && code < 127 && !SEPARATORS.contains(&c)
    })
}

/// Sanitize a cookie value by URL-encoding unsafe characters
/// Also strips CR/LF to prevent header injection
fn sanitize_cookie_value(value: &str) -> String {
    // First, strip any CR or LF characters (header injection prevention)
    let stripped: String = value.chars().filter(|&c| c != '\r' && c != '\n').collect();

    // URL-encode characters that are unsafe in cookie values
    // Per RFC 6265, cookie values should exclude CTLs, whitespace, quotes, comma, semicolon, backslash
    let mut result = String::with_capacity(stripped.len());
    for c in stripped.chars() {
        match c {
            // Safe characters - pass through
            'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '.' | '_' | '~' => result.push(c),
            // Encode everything else
            _ => {
                for byte in c.to_string().as_bytes() {
                    result.push_str(&format!("%{:02X}", byte));
                }
            }
        }
    }
    result
}

/// Build a Set-Cookie header string from name, value, and options
///
/// In production mode (NTNT_ENV=production), cookies get secure defaults:
/// - Secure: true (unless explicitly set to false)
/// - SameSite: Lax (unless explicitly set)
/// - HttpOnly: true for session/auth cookies (unless explicitly set to false)
///
/// These defaults can be overridden by explicitly setting the options.
fn build_cookie_string(name: &str, value: &str, options: &HashMap<String, Value>) -> String {
    let config = get_security_config();

    // Sanitize the cookie value to prevent injection attacks
    let safe_value = sanitize_cookie_value(value);
    let mut parts = vec![format!("{}={}", name, safe_value)];

    // Path (default: "/")
    let path = match options.get("path") {
        Some(Value::String(p)) => p.clone(),
        _ => "/".to_string(),
    };
    parts.push(format!("Path={}", path));

    // Domain
    if let Some(Value::String(domain)) = options.get("domain") {
        parts.push(format!("Domain={}", domain));
    }

    // Max-Age
    if let Some(Value::Int(max_age)) = options.get("max_age") {
        parts.push(format!("Max-Age={}", max_age));
    }

    // Expires
    if let Some(Value::String(expires)) = options.get("expires") {
        parts.push(format!("Expires={}", expires));
    }

    // HttpOnly - default to true in production for session/auth-related cookies
    let http_only = match options.get("http_only") {
        Some(Value::Bool(b)) => *b,
        Some(_) => false, // Non-bool value treated as not set
        None => {
            // In production, default HttpOnly to true for session-like cookie names
            if config.production_mode {
                let lower_name = name.to_lowercase();
                lower_name.contains("session")
                    || lower_name.contains("token")
                    || lower_name.contains("auth")
                    || lower_name.contains("csrf")
                    || lower_name.contains("jwt")
            } else {
                false
            }
        }
    };
    if http_only {
        parts.push("HttpOnly".to_string());
    }

    // Secure - default to true in production (unless explicitly false)
    let secure = match options.get("secure") {
        Some(Value::Bool(b)) => *b,
        Some(_) => false,               // Non-bool value treated as not set
        None => config.production_mode, // Default true in production
    };
    if secure {
        parts.push("Secure".to_string());
    }

    // SameSite - default to Lax in production
    match options.get("same_site") {
        Some(Value::String(same_site)) => {
            parts.push(format!("SameSite={}", same_site));
        }
        Some(_) => {
            // Non-string value: use production default if applicable
            if config.production_mode {
                parts.push("SameSite=Lax".to_string());
            }
        }
        None => {
            // In production, default to Lax for CSRF protection
            if config.production_mode {
                parts.push("SameSite=Lax".to_string());
            }
        }
    }

    // Partitioned (CHIPS)
    if let Some(Value::Bool(true)) = options.get("partitioned") {
        parts.push("Partitioned".to_string());
    }

    parts.join("; ")
}

/// Parse a Cookie header string into a map of name-value pairs
fn parse_cookie_header(header: &str) -> HashMap<String, String> {
    let mut cookies = HashMap::new();
    for part in header.split(';') {
        let trimmed = part.trim();
        if let Some((name, value)) = trimmed.split_once('=') {
            cookies.insert(name.trim().to_string(), value.trim().to_string());
        }
    }
    cookies
}

/// Start the HTTP server - this is called from the interpreter
pub fn start_server(port: u16) -> Result<tiny_http::Server> {
    let addr = format!("0.0.0.0:{}", port);
    tiny_http::Server::http(&addr)
        .map_err(|e| IntentError::runtime_error(format!("Failed to start server: {}", e)))
}

/// Start the HTTP server with timeout support (for test mode)
/// Binds to 127.0.0.1 only for security in test mode
pub fn start_server_with_timeout(
    port: u16,
    _timeout: std::time::Duration,
) -> Result<tiny_http::Server> {
    let addr = format!("127.0.0.1:{}", port);
    tiny_http::Server::http(&addr)
        .map_err(|e| IntentError::runtime_error(format!("Failed to start test server: {}", e)))
}

/// Read request body and create request Value
/// Enforces the configured max body size limit (NTNT_MAX_BODY_SIZE, default 10MB)
pub fn process_request(
    request: tiny_http::Request,
    params: HashMap<String, String>,
) -> Result<(Value, tiny_http::Request)> {
    process_request_with_defaults(request, params, FixtureHeaders::default(), &[])
}

// Dropping a tiny_http request on an error sends a bare 500. Keep that status
// but use the listener's defaults when configured, including on read failures.
fn failed_request(
    request: tiny_http::Request,
    policy: FixtureHeaders,
    defaults: &[tiny_http::Header],
    error: IntentError,
) -> IntentError {
    if !defaults.is_empty() {
        if let Err(send_error) =
            emit_response(request, tiny_http::Response::empty(500), policy, defaults)
        {
            eprintln!("Error sending 500 response: {send_error}");
        }
    }
    error
}

pub(crate) fn process_request_with_defaults(
    mut request: tiny_http::Request,
    params: HashMap<String, String>,
    policy: FixtureHeaders,
    defaults: &[tiny_http::Header],
) -> Result<(Value, tiny_http::Request)> {
    match process_request_with_limit(&mut request, params, get_security_config().max_body_size) {
        Ok(value) => Ok((value, request)),
        Err(error) => Err(failed_request(request, policy, defaults, error)),
    }
}

fn process_request_with_limit(
    request: &mut tiny_http::Request,
    params: HashMap<String, String>,
    max_size: usize,
) -> Result<Value> {
    // Check Content-Length header first for early rejection
    if let Some(content_length) = request
        .headers()
        .iter()
        .find(|h| h.field.as_str().to_ascii_lowercase() == "content-length")
        .and_then(|h| h.value.as_str().parse::<usize>().ok())
    {
        if content_length > max_size {
            return Err(IntentError::runtime_error(format!(
                "Request body too large: {} bytes exceeds limit of {} bytes. \
                 Configure with NTNT_MAX_BODY_SIZE environment variable.",
                content_length, max_size
            )));
        }
    }

    // Read the request body with size limit using take(). Keep raw bytes for
    // multipart/file uploads; expose a best-effort String body for text routes.
    use std::io::Read;
    let mut body_bytes = Vec::new();
    let mut limited_reader = request
        .as_reader()
        .take((max_size as u64).saturating_add(1));

    match limited_reader.read_to_end(&mut body_bytes) {
        Ok(n) => {
            if n > max_size {
                return Err(IntentError::runtime_error(format!(
                    "Request body too large: {} bytes exceeds limit of {} bytes. \
                     Configure with NTNT_MAX_BODY_SIZE environment variable.",
                    n, max_size
                )));
            }
        }
        Err(e) => {
            return Err(IntentError::runtime_error(format!(
                "Failed to read request body: {}",
                e
            )));
        }
    }
    let body_string = String::from_utf8_lossy(&body_bytes).to_string();

    // Create request value
    Ok(request_to_value(request, params, body_string, body_bytes))
}

/// Send a response back to the client
/// Automatically adds security headers (configurable via NTNT_SECURITY_HEADERS=false)
pub fn send_response(request: tiny_http::Request, response: &Value) -> Result<()> {
    send_response_with_options(request, response, FixtureHeaders::default())
}
pub fn send_response_with_options(
    request: tiny_http::Request,
    response: &Value,
    policy: FixtureHeaders,
) -> Result<()> {
    send_response_with_defaults(request, response, policy, &[])
}

pub(crate) fn send_response_with_defaults(
    request: tiny_http::Request,
    response: &Value,
    policy: FixtureHeaders,
    defaults: &[tiny_http::Header],
) -> Result<()> {
    let config = get_security_config();

    let (status, mut headers, body) = match response {
        // The synchronous test server cannot hold a stream open: reject
        // explicitly instead of sending an empty 200.
        Value::Map(map) if map.contains_key(crate::stdlib::realtime::SSE_KEY) => (
            501,
            HashMap::new(),
            "sse() requires the async HTTP server (ntnt run); it is unavailable in ntnt test"
                .to_string(),
        ),
        Value::Map(map) if map.contains_key(crate::stdlib::websocket::WS_KEY) => (
            501,
            HashMap::new(),
            "websocket() requires the async HTTP server (ntnt run); it is unavailable in ntnt test"
                .to_string(),
        ),
        Value::Map(map) => {
            let status = match map.get("status") {
                Some(Value::Int(s)) => *s as u16,
                _ => 200,
            };

            let headers = match map.get("headers") {
                Some(Value::Map(h)) => h.clone(),
                _ => HashMap::new(),
            };

            let body = match map.get("body") {
                Some(Value::String(b)) => b.clone(),
                _ => String::new(),
            };

            (status, headers, body)
        }
        _ => {
            return Err(failed_request(
                request,
                policy,
                defaults,
                IntentError::type_error("Response must be a map"),
            ))
        }
    };

    // Add security headers if enabled (apps can override by setting headers explicitly)
    if config.security_headers {
        let security_headers = get_default_security_headers();
        for (key, value) in security_headers {
            let already_set = headers.keys().any(|k| k.eq_ignore_ascii_case(&key))
                || defaults
                    .iter()
                    .any(|h| h.field.as_str().as_str().eq_ignore_ascii_case(&key));
            if !already_set {
                headers.insert(key, value);
            }
        }
    }

    // Cache-Control for dynamic responses (independent of security headers toggle)
    // Static files set their own Cache-Control in serve_static().
    {
        let has_cache_control = headers
            .keys()
            .any(|k| k.eq_ignore_ascii_case("cache-control"));
        if !has_cache_control && !defaults.iter().any(|h| h.field.equiv("Cache-Control")) {
            headers.insert(
                "cache-control".to_string(),
                Value::String("no-store".to_string()),
            );
        }
    }

    // from_string synthesizes text/plain before listener defaults can run.
    // Keep that fallback only when the listener has no Content-Type default.
    let mut response_builder = if defaults.iter().any(|h| h.field.equiv("Content-Type")) {
        tiny_http::Response::from_data(body.into_bytes())
    } else {
        tiny_http::Response::from_string(body)
    }
    .with_status_code(status);

    // Add headers (arrays emit multiple headers with same name, e.g., Set-Cookie)
    for (key, value) in headers {
        match value {
            Value::String(v) => {
                if let Ok(header) = tiny_http::Header::from_bytes(key.as_bytes(), v.as_bytes()) {
                    response_builder = response_builder.with_header(header);
                }
            }
            Value::Array(arr) => {
                // Array values emit multiple headers with same key
                for item in arr {
                    if let Value::String(v) = item {
                        if let Ok(header) =
                            tiny_http::Header::from_bytes(key.as_bytes(), v.as_bytes())
                        {
                            response_builder = response_builder.with_header(header);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    // Force connection close to prevent stale responses on keep-alive connections
    if let Ok(header) = tiny_http::Header::from_bytes("Connection".as_bytes(), "close".as_bytes()) {
        response_builder = response_builder.with_header(header);
    }

    // Only add server identifier in development mode
    if !config.production_mode {
        if let Ok(header) =
            tiny_http::Header::from_bytes("Server".as_bytes(), "ntnt-http".as_bytes())
        {
            response_builder = response_builder.with_header(header);
        }
    }

    emit_response(request, response_builder, policy, defaults)
}

/// Create an error response
/// In production mode (NTNT_ENV=production), error details are hidden unless
/// NTNT_DETAILED_ERRORS=true is explicitly set.
pub fn create_error_response(status: i64, message: &str) -> Value {
    create_error_response_with_context(status, message, "", "")
}

/// Create an error response with request context for better error pages.
/// `method_path` is like "GET /admin/design", `handler` is the route file/function name.
pub fn create_error_response_with_context(
    status: i64,
    message: &str,
    method_path: &str,
    handler: &str,
) -> Value {
    let is_production = std::env::var("NTNT_ENV")
        .map(|v| v == "production" || v == "prod")
        .unwrap_or(false);

    let status_text = match status {
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Error",
    };

    let body = if is_production {
        format!(
            r#"<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>{status} {status_text}</title>
<style>*{{margin:0;padding:0;box-sizing:border-box}}body{{font-family:system-ui,-apple-system,sans-serif;background:#09090b;color:#fafafa;display:flex;align-items:center;justify-content:center;min-height:100vh;padding:2rem}}.err{{text-align:center;max-width:480px}}.code{{font-size:6rem;font-weight:800;color:#c084fc;line-height:1}}.msg{{font-size:1.25rem;color:#a1a1aa;margin:1rem 0 2rem}}a{{color:#c084fc;text-decoration:none}}a:hover{{text-decoration:underline}}</style>
</head><body><div class="err"><div class="code">{status}</div><div class="msg">{status_text}</div>
<p style="color:#52525b;font-size:0.85rem;margin-bottom:1.5rem">Something went wrong processing your request.</p>
<a href="/">← Back to Home</a></div></body></html>"#,
            status = status,
            status_text = status_text,
        )
    } else {
        let escaped_error = message
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;");
        let escaped_path = method_path
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        let handler_html = if handler.is_empty() {
            String::new()
        } else {
            let escaped_handler = handler
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;");
            format!(
                r#"<div class="detail"><span class="label">Handler</span><span class="value">{}</span></div>"#,
                escaped_handler
            )
        };
        let route_html = if method_path.is_empty() {
            String::new()
        } else {
            format!(
                r#"<div class="detail"><span class="label">Route</span><span class="value">{}</span></div>"#,
                escaped_path
            )
        };

        format!(
            r#"<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>{status} {status_text} — ntnt</title>
<style>*{{margin:0;padding:0;box-sizing:border-box}}body{{font-family:system-ui,-apple-system,sans-serif;background:#09090b;color:#fafafa;padding:2rem}}.container{{max-width:800px;margin:0 auto}}.header{{display:flex;align-items:baseline;gap:1rem;margin-bottom:1.5rem;padding-bottom:1rem;border-bottom:1px solid #27272a}}.code{{font-size:3rem;font-weight:800;color:#ef4444;line-height:1}}.title{{font-size:1.5rem;color:#a1a1aa}}.error-box{{background:#1c1c1e;border:1px solid #ef4444;border-radius:12px;padding:1.25rem;margin-bottom:1.5rem;font-family:'JetBrains Mono',monospace;font-size:0.9rem;line-height:1.6;color:#fca5a5;white-space:pre-wrap;word-break:break-word}}.details{{background:#18181b;border:1px solid #27272a;border-radius:12px;padding:1.25rem;margin-bottom:1.5rem}}.detail{{display:flex;gap:1rem;padding:0.5rem 0;border-bottom:1px solid #1e1e21}}.detail:last-child{{border-bottom:none}}.label{{color:#71717a;font-size:0.8rem;text-transform:uppercase;letter-spacing:0.05em;min-width:80px;flex-shrink:0}}.value{{font-family:'JetBrains Mono',monospace;font-size:0.85rem;color:#e4e4e7}}.hint{{background:#1a1a2e;border:1px solid #312e81;border-radius:12px;padding:1.25rem;color:#a5b4fc;font-size:0.85rem;line-height:1.6}}.hint strong{{color:#c084fc}}.footer{{margin-top:2rem;color:#3f3f46;font-size:0.75rem;text-align:center}}</style>
</head><body><div class="container">
<div class="header"><div class="code">{status}</div><div class="title">{status_text}</div></div>
<div class="error-box">{error}</div>
<div class="details">{route_html}{handler_html}</div>
<div class="hint"><strong>💡 Dev Mode</strong> — This detailed error page is shown because <code>NTNT_ENV</code> is not set to <code>production</code>.<br>Set <code>NTNT_ENV=production</code> to show a clean error page to users.</div>
<div class="footer">ntnt error handler · <a href="/" style="color:#52525b">home</a></div>
</div></body></html>"#,
            status = status,
            status_text = status_text,
            error = escaped_error,
            route_html = route_html,
            handler_html = handler_html,
        )
    };

    let mut headers = HashMap::new();
    headers.insert(
        "content-type".to_string(),
        Value::String("text/html; charset=utf-8".to_string()),
    );
    create_response_value(status, headers, body)
}

/// Check if a URL is safe for redirects (prevents open redirect vulnerabilities)
/// Returns true for:
/// - Relative paths (/foo, ./bar, ../baz)
/// - Same-origin URLs (protocol-relative URLs are rejected for safety)
///   Returns false for:
/// - Absolute URLs to external domains
/// - Protocol-relative URLs (//evil.com)
/// - javascript:, data:, and other dangerous schemes
pub fn is_safe_redirect_url(url: &str) -> bool {
    let url = url.trim();

    // Empty URL is safe (will redirect to current page)
    if url.is_empty() {
        return true;
    }

    // Reject protocol-relative URLs (//evil.com/path)
    if url.starts_with("//") {
        return false;
    }

    // Reject dangerous schemes
    let lower = url.to_lowercase();
    if lower.starts_with("javascript:")
        || lower.starts_with("data:")
        || lower.starts_with("vbscript:")
        || lower.starts_with("file:")
    {
        return false;
    }

    // If it starts with a scheme (http://, https://, etc.), it's absolute
    if url.contains("://") {
        return false;
    }

    // Relative paths are safe (/path, ./path, ../path, path)
    true
}

/// Get MIME type based on file extension
pub fn get_mime_type(path: &str) -> &'static str {
    let extension = std::path::Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_lowercase();

    match extension.as_str() {
        // HTML/Web
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "application/javascript; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "xml" => "application/xml; charset=utf-8",

        // Images
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "ico" => "image/x-icon",
        "webp" => "image/webp",
        "avif" => "image/avif",

        // Fonts
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "eot" => "application/vnd.ms-fontobject",

        // Documents
        "pdf" => "application/pdf",
        "txt" => "text/plain; charset=utf-8",
        "md" => "text/markdown; charset=utf-8",

        // Data
        "csv" => "text/csv; charset=utf-8",
        "yaml" | "yml" => "application/x-yaml; charset=utf-8",

        // Archives
        "zip" => "application/zip",
        "gz" | "gzip" => "application/gzip",
        "tar" => "application/x-tar",

        // Media
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "ogv" => "video/ogg",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "flac" => "audio/flac",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "wav" => "audio/wav",
        "weba" => "audio/webm",
        "vtt" => "text/vtt; charset=utf-8",

        // WebAssembly
        "wasm" => "application/wasm",

        // Catch-all
        _ => "application/octet-stream",
    }
}

/// Serve a static file from the filesystem
pub fn serve_static_file(file_path: &str) -> Result<Value> {
    use std::fs;
    use std::io::Read;

    let path = std::path::Path::new(file_path);

    // Check if file exists
    if !path.exists() {
        return Ok(create_error_response(404, "File not found"));
    }

    // Check if it's a file (not directory)
    if !path.is_file() {
        // If it's a directory, try index.html
        let index_path = path.join("index.html");
        if index_path.is_file() {
            return serve_static_file(&index_path.to_string_lossy());
        }
        return Ok(create_error_response(404, "Not a file"));
    }

    // Get MIME type
    let mime_type = get_mime_type(file_path);

    // Read file content
    let content = if mime_type.starts_with("text/")
        || mime_type.contains("javascript")
        || mime_type.contains("json")
        || mime_type.contains("xml")
        || mime_type.contains("yaml")
    {
        // Text files - read as string
        fs::read_to_string(path)
            .map_err(|e| IntentError::runtime_error(format!("Failed to read file: {}", e)))?
    } else {
        // Binary files - read as bytes and encode as base64 or raw
        // For now, we'll read as lossy UTF-8 (works for most text, not ideal for binary)
        // A proper solution would need binary response support
        let mut file = fs::File::open(path)
            .map_err(|e| IntentError::runtime_error(format!("Failed to open file: {}", e)))?;
        let mut buffer = Vec::new();
        file.read_to_end(&mut buffer)
            .map_err(|e| IntentError::runtime_error(format!("Failed to read file: {}", e)))?;

        // For binary files, we need to handle them differently
        // For now, return raw bytes (this works with tiny_http's response)
        String::from_utf8_lossy(&buffer).to_string()
    };

    let mut headers = HashMap::new();
    headers.insert(
        "content-type".to_string(),
        Value::String(mime_type.to_string()),
    );

    // Add cache control based on file type
    headers.insert(
        "cache-control".to_string(),
        Value::String(sync_cache_control_for(file_path).to_string()),
    );

    Ok(create_response_value(200, headers, content))
}

/// Send a binary response (for static files) with ETag/conditional request support
pub fn send_static_response(request: tiny_http::Request, file_path: &str) -> Result<()> {
    send_static_response_with_options(request, file_path, FixtureHeaders::default())
}
pub fn send_static_response_with_options(
    request: tiny_http::Request,
    file_path: &str,
    policy: FixtureHeaders,
) -> Result<()> {
    send_static_response_with_defaults(request, file_path, policy, &[])
}

pub(crate) fn send_static_response_with_defaults(
    request: tiny_http::Request,
    file_path: &str,
    policy: FixtureHeaders,
    defaults: &[tiny_http::Header],
) -> Result<()> {
    let path = std::path::Path::new(file_path);
    if !path.is_file() {
        let not_found = create_error_response(404, "File not found");
        return send_response_with_defaults(request, &not_found, policy, defaults);
    }
    match static_response(&request, file_path) {
        Ok(response) => emit_response(request, response, policy, defaults),
        Err(error) => Err(failed_request(request, policy, defaults, error)),
    }
}

fn static_response(
    request: &tiny_http::Request,
    file_path: &str,
) -> Result<tiny_http::Response<std::io::Cursor<Vec<u8>>>> {
    let path = std::path::Path::new(file_path);
    use std::fs::{self, File};
    use std::io::Read;

    // Generate ETag from file metadata (size + mtime)
    let metadata = fs::metadata(path)
        .map_err(|e| IntentError::runtime_error(format!("Failed to stat file: {}", e)))?;
    let etag = if let Ok(mtime) = metadata.modified() {
        let duration = mtime
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        format!(
            "\"{}_{}_{}\"",
            metadata.len(),
            duration.as_secs(),
            duration.subsec_nanos()
        )
    } else {
        format!("\"size-{}\"", metadata.len())
    };

    // Check If-None-Match header for conditional request
    let if_none_match = request
        .headers()
        .iter()
        .find(|h| h.field.as_str() == "If-None-Match" || h.field.as_str() == "if-none-match")
        .map(|h| h.value.as_str().to_string());

    if let Some(ref client_etag) = if_none_match {
        if client_etag == &etag || client_etag == "*" {
            let etag_header = tiny_http::Header::from_bytes(b"ETag", etag.as_bytes())
                .map_err(|_| IntentError::runtime_error("Invalid header".to_string()))?;
            let cache_header = tiny_http::Header::from_bytes(
                b"Cache-Control",
                sync_cache_control_for(file_path).as_bytes(),
            )
            .map_err(|_| IntentError::runtime_error("Invalid header".to_string()))?;
            let response = tiny_http::Response::from_data(Vec::<u8>::new())
                .with_status_code(304)
                .with_header(etag_header)
                .with_header(cache_header);
            return Ok(response);
        }
    }

    // Get MIME type
    let mime_type = get_mime_type(file_path);

    // Open and read the file
    let mut file = File::open(path)
        .map_err(|e| IntentError::runtime_error(format!("Failed to open file: {}", e)))?;
    let mut buffer = Vec::new();
    file.read_to_end(&mut buffer)
        .map_err(|e| IntentError::runtime_error(format!("Failed to read file: {}", e)))?;

    // Build response with proper headers
    let content_type = tiny_http::Header::from_bytes(b"Content-Type", mime_type.as_bytes())
        .map_err(|_| IntentError::runtime_error("Invalid header".to_string()))?;
    let cache_control = tiny_http::Header::from_bytes(
        b"Cache-Control",
        sync_cache_control_for(file_path).as_bytes(),
    )
    .map_err(|_| IntentError::runtime_error("Invalid header".to_string()))?;
    let etag_header = tiny_http::Header::from_bytes(b"ETag", etag.as_bytes())
        .map_err(|_| IntentError::runtime_error("Invalid header".to_string()))?;
    let connection_close = tiny_http::Header::from_bytes(b"Connection", b"close")
        .map_err(|_| IntentError::runtime_error("Invalid header".to_string()))?;
    let server_header = tiny_http::Header::from_bytes(b"Server", b"ntnt-http")
        .map_err(|_| IntentError::runtime_error("Invalid header".to_string()))?;

    let response = tiny_http::Response::from_data(buffer)
        .with_status_code(200)
        .with_header(content_type)
        .with_header(cache_control)
        .with_header(etag_header)
        .with_header(connection_close)
        .with_header(server_header);

    Ok(response)
}

/// Returns appropriate Cache-Control value based on file type (sync server).
fn sync_cache_control_for(file_path: &str) -> &'static str {
    let ext = file_path.rsplit('.').next().unwrap_or("").to_lowercase();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "svg" | "ico" | "webp" | "avif" | "woff" | "woff2"
        | "ttf" | "eot" => "public, max-age=31536000, immutable",
        "css" | "js" => "public, max-age=86400",
        "html" | "htm" => "no-cache",
        _ => "public, max-age=3600",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Helper to wrap match_route_typed for backward-compatible test assertions
    fn match_route(path: &str, route: &Route) -> Option<HashMap<String, String>> {
        match match_route_typed(path, route) {
            MatchResult::Matched(params) => Some(params),
            _ => None,
        }
    }

    // Helper functions to check Value types without PartialEq
    fn assert_value_string(v: &Value, expected: &str) {
        match v {
            Value::String(s) => assert_eq!(s, expected),
            _ => panic!("Expected String(\"{}\"), got {:?}", expected, v),
        }
    }

    fn get_map_int(map: &HashMap<String, Value>, key: &str) -> i64 {
        match map.get(key) {
            Some(Value::Int(n)) => *n,
            other => panic!("Expected Int at key '{}', got {:?}", key, other),
        }
    }

    fn get_map_string(map: &HashMap<String, Value>, key: &str) -> String {
        match map.get(key) {
            Some(Value::String(s)) => s.clone(),
            other => panic!("Expected String at key '{}', got {:?}", key, other),
        }
    }

    fn get_map_map(map: &HashMap<String, Value>, key: &str) -> HashMap<String, Value> {
        match map.get(key) {
            Some(Value::Map(m)) => m.clone(),
            other => panic!("Expected Map at key '{}', got {:?}", key, other),
        }
    }

    #[test]
    fn test_sync_request_preserves_socket_peer_separately_from_forwarded_ip() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let client = std::thread::spawn(move || {
            use std::io::Write;
            let mut stream = std::net::TcpStream::connect(addr).unwrap();
            stream
                .write_all(
                    b"GET /email-login HTTP/1.1\r\nHost: app.test\r\nX-Forwarded-For: 203.0.113.99\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
        });

        let request = server.recv().unwrap();
        let Value::Map(request_map) =
            request_to_value(&request, HashMap::new(), String::new(), Vec::new())
        else {
            panic!("sync request should become a request map");
        };
        match request_map.get("ip") {
            Some(Value::String(ip)) => assert_eq!(ip, "203.0.113.99"),
            other => panic!("expected compatibility forwarded IP, got {other:?}"),
        }
        match request_map.get("peer_ip") {
            Some(Value::String(ip)) => assert_eq!(ip, "127.0.0.1"),
            other => panic!("expected immutable socket peer IP, got {other:?}"),
        }
        request.respond(tiny_http::Response::empty(204)).unwrap();
        client.join().unwrap();
    }

    // ===========================================
    // Route Pattern Parsing Tests
    // ===========================================

    #[test]
    fn test_parse_route_pattern_static() {
        let segments = parse_route_pattern("/users");
        assert_eq!(segments.len(), 1);
        match &segments[0] {
            RouteSegment::Static(s) => assert_eq!(s, "users"),
            _ => panic!("Expected static segment"),
        }
    }

    #[test]
    fn test_parse_route_pattern_static_nested() {
        let segments = parse_route_pattern("/api/v1/users");
        assert_eq!(segments.len(), 3);
        match &segments[0] {
            RouteSegment::Static(s) => assert_eq!(s, "api"),
            _ => panic!("Expected static segment"),
        }
        match &segments[1] {
            RouteSegment::Static(s) => assert_eq!(s, "v1"),
            _ => panic!("Expected static segment"),
        }
        match &segments[2] {
            RouteSegment::Static(s) => assert_eq!(s, "users"),
            _ => panic!("Expected static segment"),
        }
    }

    #[test]
    fn test_parse_route_pattern_single_param() {
        let segments = parse_route_pattern("/users/{id}");
        assert_eq!(segments.len(), 2);
        match &segments[0] {
            RouteSegment::Static(s) => assert_eq!(s, "users"),
            _ => panic!("Expected static segment"),
        }
        match &segments[1] {
            RouteSegment::Param { name, .. } => assert_eq!(name, "id"),
            _ => panic!("Expected param segment"),
        }
    }

    #[test]
    fn test_parse_route_pattern_multiple_params() {
        let segments = parse_route_pattern("/users/{user_id}/posts/{post_id}");
        assert_eq!(segments.len(), 4);
        match &segments[0] {
            RouteSegment::Static(s) => assert_eq!(s, "users"),
            _ => panic!("Expected static segment"),
        }
        match &segments[1] {
            RouteSegment::Param { name, .. } => assert_eq!(name, "user_id"),
            _ => panic!("Expected param segment"),
        }
        match &segments[2] {
            RouteSegment::Static(s) => assert_eq!(s, "posts"),
            _ => panic!("Expected static segment"),
        }
        match &segments[3] {
            RouteSegment::Param { name, .. } => assert_eq!(name, "post_id"),
            _ => panic!("Expected param segment"),
        }
    }

    #[test]
    fn test_parse_route_pattern_root() {
        let segments = parse_route_pattern("/");
        assert_eq!(segments.len(), 0);
    }

    // ===========================================
    // Route Matching Tests
    // ===========================================

    #[test]
    fn test_match_route_static_exact() {
        let route = Route {
            method: "GET".to_string(),
            pattern: "/users".to_string(),
            segments: parse_route_pattern("/users"),
        };
        let result = match_route("/users", &route);
        assert!(result.is_some());
        assert!(result.unwrap().is_empty());
    }

    #[test]
    fn test_match_route_static_no_match() {
        let route = Route {
            method: "GET".to_string(),
            pattern: "/users".to_string(),
            segments: parse_route_pattern("/users"),
        };
        let result = match_route("/posts", &route);
        assert!(result.is_none());
    }

    #[test]
    fn test_match_route_with_param() {
        let route = Route {
            method: "GET".to_string(),
            pattern: "/users/{id}".to_string(),
            segments: parse_route_pattern("/users/{id}"),
        };
        let result = match_route("/users/123", &route);
        assert!(result.is_some());
        let params = result.unwrap();
        assert_eq!(params.get("id"), Some(&"123".to_string()));
    }

    #[test]
    fn test_match_route_with_multiple_params() {
        let route = Route {
            method: "GET".to_string(),
            pattern: "/users/{user_id}/posts/{post_id}".to_string(),
            segments: parse_route_pattern("/users/{user_id}/posts/{post_id}"),
        };
        let result = match_route("/users/42/posts/99", &route);
        assert!(result.is_some());
        let params = result.unwrap();
        assert_eq!(params.get("user_id"), Some(&"42".to_string()));
        assert_eq!(params.get("post_id"), Some(&"99".to_string()));
    }

    #[test]
    fn test_match_route_wrong_segment_count() {
        let route = Route {
            method: "GET".to_string(),
            pattern: "/users/{id}".to_string(),
            segments: parse_route_pattern("/users/{id}"),
        };
        // Too few segments
        let result = match_route("/users", &route);
        assert!(result.is_none());

        // Too many segments
        let result = match_route("/users/123/extra", &route);
        assert!(result.is_none());
    }

    #[test]
    fn test_match_route_root() {
        let route = Route {
            method: "GET".to_string(),
            pattern: "/".to_string(),
            segments: parse_route_pattern("/"),
        };
        let result = match_route("/", &route);
        assert!(result.is_some());
        assert!(result.unwrap().is_empty());
    }

    #[test]
    fn test_canonical_route_path_is_the_spelling_the_router_matches() {
        for (path, canonical) in [
            ("", "/"),
            ("/", "/"),
            ("//", "/"),
            ("/admin", "/admin"),
            ("//admin", "/admin"),
            ("/admin/", "/admin"),
            ("/admin//panel", "/admin/panel"),
            ("///admin///panel///", "/admin/panel"),
        ] {
            assert_eq!(canonical_route_path(path), canonical, "{path:?}");
        }

        // Sync and async routers select a route for exactly the paths whose
        // canonical form is that route.
        let mut state = ServerState::new();
        state.add_route("GET", "/admin/panel", Value::Unit);
        let async_route = crate::stdlib::http_server_async::Route {
            method: "GET".to_string(),
            pattern: "/admin/panel".to_string(),
            segments: crate::stdlib::http_server_async::parse_route_pattern("/admin/panel"),
        };
        for path in [
            "/admin/panel",
            "//admin/panel",
            "/admin//panel/",
            "/admin/panel/",
            "/admin/panelx",
            "/admin",
            "/admin/panel/x",
        ] {
            let canonical_match = canonical_route_path(path) == "/admin/panel";
            assert_eq!(
                state.find_route("GET", path).is_some(),
                canonical_match,
                "{path}"
            );
            assert_eq!(
                crate::stdlib::http_server_async::match_route(path, &async_route).is_some(),
                canonical_match,
                "{path}"
            );
        }
    }

    // ===========================================
    // ServerState Tests
    // ===========================================

    #[test]
    fn test_server_state_new() {
        let state = ServerState::new();
        assert_eq!(state.route_count(), 0);
    }

    #[test]
    fn test_server_state_add_route() {
        let mut state = ServerState::new();
        state.add_route("GET", "/users", Value::Unit);
        assert_eq!(state.route_count(), 1);
    }

    #[test]
    fn test_server_state_find_route() {
        let mut state = ServerState::new();
        state.add_route("GET", "/users/{id}", Value::String("handler".to_string()));

        let result = state.find_route("GET", "/users/123");
        assert!(result.is_some());
        let (handler, params, _index) = result.unwrap();
        assert_value_string(&handler, "handler");
        assert_eq!(params.get("id"), Some(&"123".to_string()));
    }

    #[test]
    fn test_server_state_find_route_wrong_method() {
        let mut state = ServerState::new();
        state.add_route("GET", "/users", Value::Unit);

        let result = state.find_route("POST", "/users");
        assert!(result.is_none());
    }

    #[test]
    fn test_server_state_head_falls_back_to_get_route() {
        let mut state = ServerState::new();
        state.add_route("GET", "/users/{id}", Value::String("handler".to_string()));

        let result = state.find_route("HEAD", "/users/123");
        assert!(result.is_some(), "HEAD should fall back to GET route");
        let (handler, params, _index) = result.unwrap();
        assert_value_string(&handler, "handler");
        assert_eq!(params.get("id"), Some(&"123".to_string()));
    }

    #[test]
    fn test_server_state_head_prefers_explicit_head_route() {
        let mut state = ServerState::new();
        state.add_route("HEAD", "/health", Value::String("head_handler".to_string()));
        state.add_route("GET", "/health", Value::String("get_handler".to_string()));

        let result = state.find_route("HEAD", "/health");
        assert!(result.is_some());
        let (handler, _params, _index) = result.unwrap();
        assert_value_string(&handler, "head_handler");
    }

    #[test]
    fn test_server_state_head_fallback_preserves_type_mismatch() {
        let mut state = ServerState::new();
        state.add_route(
            "GET",
            "/users/{id:Int}",
            Value::String("handler".to_string()),
        );

        let result = state.find_route_typed("HEAD", "/users/not-a-number");
        match result {
            RouteMatchResult::TypeMismatch {
                param_name,
                expected,
                got,
            } => {
                assert_eq!(param_name, "id");
                assert_eq!(expected, "Int");
                assert_eq!(got, "not-a-number");
            }
            other => panic!(
                "expected TypeMismatch from HEAD->GET fallback, got {:?}",
                other
            ),
        }
    }

    #[test]
    fn test_server_state_explicit_head_type_mismatch_blocks_get_fallback() {
        let mut state = ServerState::new();
        state.add_route(
            "HEAD",
            "/users/{id:Int}",
            Value::String("head_handler".to_string()),
        );
        state.add_route(
            "GET",
            "/users/{name}",
            Value::String("get_handler".to_string()),
        );

        let result = state.find_route_typed("HEAD", "/users/foo");
        match result {
            RouteMatchResult::TypeMismatch {
                param_name,
                expected,
                got,
            } => {
                assert_eq!(param_name, "id");
                assert_eq!(expected, "Int");
                assert_eq!(got, "foo");
            }
            other => panic!(
                "expected explicit HEAD TypeMismatch to block GET fallback, got {:?}",
                other
            ),
        }
    }

    #[test]
    fn test_server_state_find_route_no_match() {
        let mut state = ServerState::new();
        state.add_route("GET", "/users", Value::Unit);

        let result = state.find_route("GET", "/posts");
        assert!(result.is_none());
    }

    #[test]
    fn response_headers_merge_atomically_with_a_bounded_wire_size() {
        let mut headers = ResponseHeaders::default();
        let values = |size| {
            Value::Map(HashMap::from([(
                "x".into(),
                Value::String("a".repeat(size)),
            )]))
        };
        headers.register(&values(16 * 1024 - 5)).unwrap();
        assert!(headers.register(&values(16 * 1024 - 4)).is_err());
        assert!(headers
            .register(&Value::Map(HashMap::from([(
                "y".into(),
                Value::String("b".into())
            )])))
            .is_err());
        assert_eq!(headers.0.len(), 1);
        assert_eq!(headers.0["x"].len(), 16 * 1024 - 5);
    }

    #[test]
    fn test_server_state_clear() {
        let mut state = ServerState::new();
        state.add_route("GET", "/users", Value::Unit);
        state.add_route("POST", "/users", Value::Unit);
        assert_eq!(state.route_count(), 2);

        state.clear();
        assert_eq!(state.route_count(), 0);
    }

    #[test]
    fn test_server_state_multiple_routes() {
        let mut state = ServerState::new();
        state.add_route("GET", "/", Value::String("home".to_string()));
        state.add_route("GET", "/users", Value::String("list_users".to_string()));
        state.add_route("GET", "/users/{id}", Value::String("get_user".to_string()));
        state.add_route("POST", "/users", Value::String("create_user".to_string()));

        assert_eq!(state.route_count(), 4);

        // Test finding each route
        let (handler, _, _) = state.find_route("GET", "/").unwrap();
        assert_value_string(&handler, "home");

        let (handler, _, _) = state.find_route("GET", "/users").unwrap();
        assert_value_string(&handler, "list_users");

        let (handler, params, _) = state.find_route("GET", "/users/42").unwrap();
        assert_value_string(&handler, "get_user");
        assert_eq!(params.get("id"), Some(&"42".to_string()));

        let (handler, _, _) = state.find_route("POST", "/users").unwrap();
        assert_value_string(&handler, "create_user");
    }

    // ===========================================
    // JSON Conversion Tests
    // ===========================================

    #[test]
    fn test_intent_value_to_json_int() {
        let value = Value::Int(42);
        let json = intent_value_to_json(&value);
        assert_eq!(json, serde_json::json!(42));
    }

    #[test]
    fn test_intent_value_to_json_float() {
        let value = Value::Float(12.34);
        let json = intent_value_to_json(&value);
        assert_eq!(json, serde_json::json!(12.34));
    }

    #[test]
    fn test_intent_value_to_json_string() {
        let value = Value::String("hello".to_string());
        let json = intent_value_to_json(&value);
        assert_eq!(json, serde_json::json!("hello"));
    }

    #[test]
    fn test_intent_value_to_json_bool() {
        let value = Value::Bool(true);
        let json = intent_value_to_json(&value);
        assert_eq!(json, serde_json::json!(true));
    }

    #[test]
    fn test_intent_value_to_json_array() {
        let value = Value::array(vec![Value::Int(1), Value::Int(2), Value::Int(3)]);
        let json = intent_value_to_json(&value);
        assert_eq!(json, serde_json::json!([1, 2, 3]));
    }

    #[test]
    fn test_intent_value_to_json_map() {
        let mut map = HashMap::new();
        map.insert("name".to_string(), Value::String("Alice".to_string()));
        map.insert("age".to_string(), Value::Int(30));
        let value = Value::Map(map);
        let json = intent_value_to_json(&value);

        assert_eq!(json["name"], serde_json::json!("Alice"));
        assert_eq!(json["age"], serde_json::json!(30));
    }

    #[test]
    fn test_intent_value_to_json_unit() {
        let value = Value::Unit;
        let json = intent_value_to_json(&value);
        assert_eq!(json, serde_json::Value::Null);
    }

    #[test]
    fn test_intent_value_to_json_nested() {
        let mut inner_map = HashMap::new();
        inner_map.insert("city".to_string(), Value::String("NYC".to_string()));

        let mut map = HashMap::new();
        map.insert("user".to_string(), Value::String("Bob".to_string()));
        map.insert("address".to_string(), Value::Map(inner_map));
        map.insert(
            "scores".to_string(),
            Value::array(vec![Value::Int(100), Value::Int(95)]),
        );

        let value = Value::Map(map);
        let json = intent_value_to_json(&value);

        assert_eq!(json["user"], serde_json::json!("Bob"));
        assert_eq!(json["address"]["city"], serde_json::json!("NYC"));
        assert_eq!(json["scores"], serde_json::json!([100, 95]));
    }

    // ===========================================
    // Response Helper Tests
    // ===========================================

    #[test]
    fn test_create_response_value() {
        let mut headers = HashMap::new();
        headers.insert("x-custom".to_string(), Value::String("test".to_string()));

        let response = create_response_value(201, headers, "Created".to_string());

        match response {
            Value::Map(map) => {
                assert_eq!(get_map_int(&map, "status"), 201);
                assert_eq!(get_map_string(&map, "body"), "Created");

                let hdrs = get_map_map(&map, "headers");
                assert_eq!(get_map_string(&hdrs, "x-custom"), "test");
            }
            _ => panic!("Expected response to be a map"),
        }
    }

    #[test]
    fn test_create_error_response() {
        let response = create_error_response(500, "Internal Server Error");

        match response {
            Value::Map(map) => {
                assert_eq!(get_map_int(&map, "status"), 500);
                let body = get_map_string(&map, "body");
                assert!(body.contains("500"), "Body should contain status code");
                assert!(
                    body.contains("Internal Server Error"),
                    "Body should contain error text in dev mode"
                );
                let headers = get_map_map(&map, "headers");
                assert_eq!(
                    get_map_string(&headers, "content-type"),
                    "text/html; charset=utf-8"
                );
            }
            _ => panic!("Expected response to be a map"),
        }
    }

    // ===========================================
    // Module Init Tests
    // ===========================================

    #[test]
    fn test_init_module_has_all_functions() {
        let module = init();

        // Check all response helper functions exist
        assert!(module.contains_key("text"));
        assert!(module.contains_key("html"));
        assert!(module.contains_key("json"));
        assert!(module.contains_key("status"));
        assert!(module.contains_key("redirect"));
        assert!(module.contains_key("not_found"));
        assert!(module.contains_key("error"));
    }

    #[test]
    fn test_text_function() {
        let module = init();
        if let Some(Value::NativeFunction { func, .. }) = module.get("text") {
            let args = vec![Value::String("Hello".to_string())];
            let result = func(&args);
            assert!(result.is_ok());

            if let Value::Map(map) = result.unwrap() {
                assert_eq!(get_map_int(&map, "status"), 200);
                assert_eq!(get_map_string(&map, "body"), "Hello");

                let headers = get_map_map(&map, "headers");
                assert_eq!(
                    get_map_string(&headers, "content-type"),
                    "text/plain; charset=utf-8"
                );
            } else {
                panic!("Expected Map response");
            }
        } else {
            panic!("text function not found");
        }
    }

    #[test]
    fn test_html_function() {
        let module = init();
        if let Some(Value::NativeFunction { func, .. }) = module.get("html") {
            let args = vec![Value::String("<h1>Test</h1>".to_string())];
            let result = func(&args);
            assert!(result.is_ok());

            if let Value::Map(map) = result.unwrap() {
                assert_eq!(get_map_int(&map, "status"), 200);
                assert_eq!(get_map_string(&map, "body"), "<h1>Test</h1>");

                let headers = get_map_map(&map, "headers");
                assert_eq!(
                    get_map_string(&headers, "content-type"),
                    "text/html; charset=utf-8"
                );
            } else {
                panic!("Expected Map response");
            }
        } else {
            panic!("html function not found");
        }
    }

    #[test]
    fn test_json_function() {
        let module = init();
        if let Some(Value::NativeFunction { func, .. }) = module.get("json") {
            let mut map = HashMap::new();
            map.insert("key".to_string(), Value::String("value".to_string()));

            let args = vec![Value::Map(map)];
            let result = func(&args);
            assert!(result.is_ok());

            if let Value::Map(resp) = result.unwrap() {
                assert_eq!(get_map_int(&resp, "status"), 200);

                let headers = get_map_map(&resp, "headers");
                assert_eq!(get_map_string(&headers, "content-type"), "application/json");

                // Verify body is valid JSON
                let body = get_map_string(&resp, "body");
                let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
                assert_eq!(parsed["key"], "value");
            } else {
                panic!("Expected Map response");
            }
        } else {
            panic!("json function not found");
        }
    }

    #[test]
    fn test_status_function() {
        let module = init();
        if let Some(Value::NativeFunction { func, .. }) = module.get("status") {
            let args = vec![Value::Int(404), Value::String("Not Found".to_string())];
            let result = func(&args);
            assert!(result.is_ok());

            if let Value::Map(map) = result.unwrap() {
                assert_eq!(get_map_int(&map, "status"), 404);
                assert_eq!(get_map_string(&map, "body"), "Not Found");
            } else {
                panic!("Expected Map response");
            }
        } else {
            panic!("status function not found");
        }
    }

    #[test]
    fn test_redirect_function() {
        let module = init();
        if let Some(Value::NativeFunction { func, .. }) = module.get("redirect") {
            let args = vec![Value::String("/new-location".to_string())];
            let result = func(&args);
            assert!(result.is_ok());

            if let Value::Map(map) = result.unwrap() {
                assert_eq!(get_map_int(&map, "status"), 302);

                let headers = get_map_map(&map, "headers");
                assert_eq!(get_map_string(&headers, "location"), "/new-location");
            } else {
                panic!("Expected Map response");
            }
        } else {
            panic!("redirect function not found");
        }
    }

    #[test]
    fn test_not_found_function() {
        let module = init();
        if let Some(Value::NativeFunction { func, .. }) = module.get("not_found") {
            let args: Vec<Value> = vec![];
            let result = func(&args);
            assert!(result.is_ok());

            if let Value::Map(map) = result.unwrap() {
                assert_eq!(get_map_int(&map, "status"), 404);
                assert_eq!(get_map_string(&map, "body"), "Not Found");
            } else {
                panic!("Expected Map response");
            }
        } else {
            panic!("not_found function not found");
        }
    }

    #[test]
    fn test_error_function() {
        let module = init();
        if let Some(Value::NativeFunction { func, .. }) = module.get("error") {
            let args = vec![Value::String("Something went wrong".to_string())];
            let result = func(&args);
            assert!(result.is_ok());

            if let Value::Map(map) = result.unwrap() {
                assert_eq!(get_map_int(&map, "status"), 500);
                assert_eq!(get_map_string(&map, "body"), "Something went wrong");
            } else {
                panic!("Expected Map response");
            }
        } else {
            panic!("error function not found");
        }
    }

    // ===========================================
    // Error Handling Tests
    // ===========================================

    #[test]
    fn test_text_wrong_type() {
        let module = init();
        if let Some(Value::NativeFunction { func, .. }) = module.get("text") {
            let args = vec![Value::Int(42)];
            let result = func(&args);
            assert!(result.is_err());
        }
    }

    #[test]
    fn test_html_wrong_type() {
        let module = init();
        if let Some(Value::NativeFunction { func, .. }) = module.get("html") {
            let args = vec![Value::Int(42)];
            let result = func(&args);
            assert!(result.is_err());
        }
    }

    #[test]
    fn test_status_wrong_type() {
        let module = init();
        if let Some(Value::NativeFunction { func, .. }) = module.get("status") {
            // Wrong first arg type
            let args = vec![
                Value::String("404".to_string()),
                Value::String("Not Found".to_string()),
            ];
            let result = func(&args);
            assert!(result.is_err());
        }
    }

    #[test]
    fn test_redirect_wrong_type() {
        let module = init();
        if let Some(Value::NativeFunction { func, .. }) = module.get("redirect") {
            let args = vec![Value::Int(302)];
            let result = func(&args);
            assert!(result.is_err());
        }
    }

    #[test]
    fn test_error_wrong_type() {
        let module = init();
        if let Some(Value::NativeFunction { func, .. }) = module.get("error") {
            let args = vec![Value::Int(500)];
            let result = func(&args);
            assert!(result.is_err());
        }
    }

    // ===========================================
    // MIME Type Detection Tests
    // ===========================================

    #[test]
    fn test_mime_type_html() {
        assert_eq!(get_mime_type("index.html"), "text/html; charset=utf-8");
        assert_eq!(get_mime_type("page.htm"), "text/html; charset=utf-8");
    }

    #[test]
    fn test_mime_type_css() {
        assert_eq!(get_mime_type("styles.css"), "text/css; charset=utf-8");
    }

    #[test]
    fn test_mime_type_javascript() {
        assert_eq!(
            get_mime_type("app.js"),
            "application/javascript; charset=utf-8"
        );
        assert_eq!(
            get_mime_type("module.mjs"),
            "application/javascript; charset=utf-8"
        );
    }

    #[test]
    fn test_mime_type_json() {
        assert_eq!(
            get_mime_type("data.json"),
            "application/json; charset=utf-8"
        );
    }

    #[test]
    fn test_mime_type_images() {
        assert_eq!(get_mime_type("photo.png"), "image/png");
        assert_eq!(get_mime_type("photo.jpg"), "image/jpeg");
        assert_eq!(get_mime_type("photo.jpeg"), "image/jpeg");
        assert_eq!(get_mime_type("logo.gif"), "image/gif");
        assert_eq!(get_mime_type("icon.svg"), "image/svg+xml");
        assert_eq!(get_mime_type("favicon.ico"), "image/x-icon");
        assert_eq!(get_mime_type("image.webp"), "image/webp");
        assert_eq!(get_mime_type("image.avif"), "image/avif");
    }

    #[test]
    fn test_mime_type_media() {
        for (file, mime) in [
            ("clip.mp4", "video/mp4"),
            ("clip.m4v", "video/mp4"),
            ("clip.webm", "video/webm"),
            ("clip.ogv", "video/ogg"),
            ("clip.mov", "video/quicktime"),
            ("song.mp3", "audio/mpeg"),
            ("song.m4a", "audio/mp4"),
            ("song.aac", "audio/aac"),
            ("song.flac", "audio/flac"),
            ("song.ogg", "audio/ogg"),
            ("song.oga", "audio/ogg"),
            ("song.opus", "audio/ogg"),
            ("song.wav", "audio/wav"),
            ("song.weba", "audio/webm"),
            ("captions.vtt", "text/vtt; charset=utf-8"),
            ("module.wasm", "application/wasm"),
        ] {
            assert_eq!(get_mime_type(file), mime, "{file}");
        }
    }

    #[test]
    fn test_mime_type_fonts() {
        assert_eq!(get_mime_type("font.woff"), "font/woff");
        assert_eq!(get_mime_type("font.woff2"), "font/woff2");
        assert_eq!(get_mime_type("font.ttf"), "font/ttf");
        assert_eq!(get_mime_type("font.otf"), "font/otf");
    }

    #[test]
    fn test_mime_type_unknown() {
        assert_eq!(get_mime_type("file.xyz"), "application/octet-stream");
        assert_eq!(get_mime_type("noextension"), "application/octet-stream");
    }

    #[test]
    fn test_mime_type_case_insensitive() {
        assert_eq!(get_mime_type("index.HTML"), "text/html; charset=utf-8");
        assert_eq!(get_mime_type("styles.CSS"), "text/css; charset=utf-8");
        assert_eq!(get_mime_type("image.PNG"), "image/png");
    }

    // ===========================================
    // ServerState Static Directory Tests
    // ===========================================

    #[test]
    fn test_server_state_add_static_dir() {
        let mut state = ServerState::new();
        state.add_static_dir("/static".to_string(), "./public".to_string());
        assert_eq!(state.static_dirs.len(), 1);
    }

    #[test]
    fn test_server_state_multiple_static_dirs() {
        let mut state = ServerState::new();
        state.add_static_dir("/static".to_string(), "./public".to_string());
        state.add_static_dir("/assets".to_string(), "./assets".to_string());
        assert_eq!(state.static_dirs.len(), 2);
    }

    #[test]
    fn test_server_state_clear_includes_static_dirs() {
        let mut state = ServerState::new();
        state.add_route("GET", "/", Value::Unit);
        state.add_static_dir("/static".to_string(), "./public".to_string());
        state.add_middleware(Value::Unit);

        state.clear();

        assert_eq!(state.route_count(), 0);
        assert_eq!(state.static_dirs.len(), 0);
        assert_eq!(state.middleware.len(), 0);
    }

    // ===========================================
    // ServerState Middleware Tests
    // ===========================================

    #[test]
    fn test_server_state_add_middleware() {
        let mut state = ServerState::new();
        state.add_middleware(Value::String("logger".to_string()));
        assert_eq!(state.middleware.len(), 1);
    }

    #[test]
    fn test_server_state_multiple_middleware() {
        let mut state = ServerState::new();
        state.add_middleware(Value::String("logger".to_string()));
        state.add_middleware(Value::String("auth".to_string()));
        state.add_middleware(Value::String("cors".to_string()));
        assert_eq!(state.middleware.len(), 3);
    }

    #[test]
    fn test_server_state_get_middleware() {
        let mut state = ServerState::new();
        state.add_middleware(Value::String("logger".to_string()));
        state.add_middleware(Value::String("auth".to_string()));

        let middleware = state.get_middleware();
        assert_eq!(middleware.len(), 2);
    }

    // ===========================================
    // Static File Path Matching Tests
    // ===========================================

    #[test]
    fn test_find_static_file_basic() {
        let mut state = ServerState::new();
        // Use temp directory for testing
        let temp_dir = std::env::temp_dir();
        let test_dir = temp_dir.join("intent_test_static");
        let _ = std::fs::create_dir_all(&test_dir);
        let test_file = test_dir.join("test.txt");
        let _ = std::fs::write(&test_file, "test content");

        state.add_static_dir(
            "/static".to_string(),
            test_dir.to_string_lossy().to_string(),
        );

        let result = state.find_static_file("/static/test.txt");
        assert!(result.is_some());

        // Cleanup
        let _ = std::fs::remove_file(&test_file);
        let _ = std::fs::remove_dir(&test_dir);
    }

    #[test]
    fn test_find_static_file_no_match() {
        let mut state = ServerState::new();
        state.add_static_dir("/static".to_string(), "./nonexistent".to_string());

        // Path doesn't match prefix
        let result = state.find_static_file("/other/file.txt");
        assert!(result.is_none());
    }

    #[test]
    fn test_static_extension_allowlist_filters_lookup() {
        let temp_dir = std::env::temp_dir().join(format!("ntnt_static_ext_{}", std::process::id()));
        let _ = std::fs::create_dir_all(temp_dir.join("img"));
        for name in [
            "style.css",
            "img/photo.PNG",
            "run.sh",
            "evil.tnt",
            "setup.exe",
            "README",
            ".env",
            ".private.css",
        ] {
            std::fs::write(temp_dir.join(name), b"x").unwrap();
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(temp_dir.join("setup.exe"), temp_dir.join("alias.css")).unwrap();
        let mut state = ServerState::new();
        state.add_static_dir_with_extensions(
            "/assets".to_string(),
            temp_dir.to_string_lossy().to_string(),
            Some(vec!["css".to_string(), "png".to_string()]),
        );
        assert!(state.find_static_file("/assets/style.css").is_some());
        assert!(
            state.find_static_file("/assets/img/photo.PNG").is_some(),
            "case-insensitive"
        );
        for denied in [
            "/assets/run.sh",
            "/assets/evil.tnt",
            "/assets/setup.exe",
            "/assets/README",
            "/assets/.env",
            "/assets/.private.css",
            "/assets",
        ] {
            assert!(
                state.find_static_file(denied).is_none(),
                "{denied} must not be served"
            );
        }
        #[cfg(unix)]
        assert!(
            state.find_static_file("/assets/alias.css").is_none(),
            "symlink target must satisfy the allowlist"
        );
        // Without an allowlist the same files are still served (unchanged default).
        let mut open = ServerState::new();
        open.add_static_dir(
            "/assets".to_string(),
            temp_dir.to_string_lossy().to_string(),
        );
        assert!(open.find_static_file("/assets/run.sh").is_some());
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_parse_static_extensions() {
        assert_eq!(parse_static_extensions(None).unwrap(), None);
        let value = Value::Map(HashMap::from([(
            "extensions".to_string(),
            Value::array(vec![
                Value::String(".CSS".to_string()),
                Value::String("png".to_string()),
                Value::String("css".to_string()),
            ]),
        )]));
        assert_eq!(
            parse_static_extensions(Some(&value)).unwrap(),
            Some(vec!["css".to_string(), "png".to_string()])
        );
        for bad in [
            Value::String("css".to_string()),
            Value::Map(HashMap::from([("ext".to_string(), Value::array(vec![]))])),
            Value::Map(HashMap::from([(
                "extensions".to_string(),
                Value::array(vec![]),
            )])),
            Value::Map(HashMap::from([(
                "extensions".to_string(),
                Value::String("css".to_string()),
            )])),
            Value::Map(HashMap::from([(
                "extensions".to_string(),
                Value::array(vec![Value::String("c/ss".to_string())]),
            )])),
        ] {
            assert!(parse_static_extensions(Some(&bad)).is_err(), "{bad:?}");
        }
        assert!(static_extension_allowed("anything", None));
        let allowed = vec!["pdf".to_string()];
        assert!(static_extension_allowed("docs/a.PDF", Some(&allowed)));
        assert!(!static_extension_allowed("docs/.pdf", Some(&allowed)));
        assert!(!static_extension_allowed(
            "docs/.hidden.pdf",
            Some(&allowed)
        ));
        assert!(!static_extension_allowed("docs/a", Some(&allowed)));
    }

    // ===========================================
    // Cache Control Tests
    // ===========================================

    #[test]
    fn test_cache_control_images_immutable() {
        assert_eq!(
            sync_cache_control_for("photo.jpg"),
            "public, max-age=31536000, immutable"
        );
        assert_eq!(
            sync_cache_control_for("icon.svg"),
            "public, max-age=31536000, immutable"
        );
        assert_eq!(
            sync_cache_control_for("font.woff2"),
            "public, max-age=31536000, immutable"
        );
    }

    #[test]
    fn test_cache_control_css_js_daily() {
        assert_eq!(sync_cache_control_for("style.css"), "public, max-age=86400");
        assert_eq!(sync_cache_control_for("app.js"), "public, max-age=86400");
    }

    #[test]
    fn test_cache_control_html_no_cache() {
        assert_eq!(sync_cache_control_for("index.html"), "no-cache");
    }

    #[test]
    fn test_cache_control_default() {
        assert_eq!(sync_cache_control_for("data.json"), "public, max-age=3600");
        assert_eq!(sync_cache_control_for("readme.txt"), "public, max-age=3600");
    }

    // ===========================================
    // Error Response Tests (for contract validation)
    // ===========================================

    #[test]
    fn test_create_error_response_400_bad_request() {
        let resp = create_error_response(400, "Bad Request: Precondition failed");
        if let Value::Map(map) = resp {
            assert_eq!(get_map_int(&map, "status"), 400);
            let body = get_map_string(&map, "body");
            assert!(body.contains("400"), "Body should contain status code");
            assert!(
                body.contains("Precondition failed"),
                "Body should contain error detail in dev mode"
            );
            let headers = get_map_map(&map, "headers");
            assert_eq!(
                get_map_string(&headers, "content-type"),
                "text/html; charset=utf-8"
            );
        } else {
            panic!("Expected Map response");
        }
    }

    #[test]
    fn test_create_error_response_500_server_error() {
        let resp = create_error_response(500, "Internal Error: Postcondition failed");
        if let Value::Map(map) = resp {
            assert_eq!(get_map_int(&map, "status"), 500);
            let body = get_map_string(&map, "body");
            assert!(body.contains("500"));
            assert!(body.contains("Postcondition failed"));
        } else {
            panic!("Expected Map response");
        }
    }

    #[test]
    fn test_create_error_response_404_not_found() {
        let resp = create_error_response(404, "Not Found: /api/missing");
        if let Value::Map(map) = resp {
            assert_eq!(get_map_int(&map, "status"), 404);
            let body = get_map_string(&map, "body");
            assert!(body.contains("404"));
            assert!(body.contains("/api/missing"));
        } else {
            panic!("Expected Map response");
        }
    }

    #[test]
    fn test_create_error_response_custom_status() {
        let resp = create_error_response(503, "Service Unavailable");
        if let Value::Map(map) = resp {
            assert_eq!(get_map_int(&map, "status"), 503);
            let body = get_map_string(&map, "body");
            assert!(body.contains("503"));
            assert!(body.contains("Service Unavailable"));
        } else {
            panic!("Expected Map response");
        }
    }

    // ===========================================
    // Contract Error Message Format Tests
    // ===========================================

    #[test]
    fn test_error_response_contains_contract_message() {
        // Simulate a contract violation error message
        let msg = "Precondition failed in 'create_user': req.body != \"\"";
        let resp = create_error_response(400, &format!("Bad Request: {}", msg));
        if let Value::Map(map) = resp {
            let body = get_map_string(&map, "body");
            assert!(body.contains("Precondition failed"));
            assert!(body.contains("create_user"));
            assert!(body.contains("req.body"));
        } else {
            panic!("Expected Map response");
        }
    }

    #[test]
    fn test_error_response_postcondition_message() {
        let msg = "Postcondition failed in 'divide': result * b == a";
        let resp = create_error_response(500, &format!("Internal Error: {}", msg));
        if let Value::Map(map) = resp {
            let body = get_map_string(&map, "body");
            assert!(body.contains("Postcondition failed"));
            assert!(body.contains("divide"));
        } else {
            panic!("Expected Map response");
        }
    }

    // ===========================================
    // Cache-Control Header Tests
    // ===========================================

    #[test]
    fn test_apply_security_headers_adds_cache_control() {
        // Dynamic response with no Cache-Control should get "no-store"
        let mut response = HashMap::new();
        response.insert("status".to_string(), Value::Int(200));
        response.insert("headers".to_string(), Value::Map(HashMap::new()));
        response.insert("body".to_string(), Value::String("hello".to_string()));

        apply_security_headers(&mut response);

        let headers = match response.get("headers") {
            Some(Value::Map(h)) => h,
            _ => panic!("Expected headers map"),
        };
        assert_value_string(
            headers
                .get("cache-control")
                .expect("cache-control should be set"),
            "no-store",
        );
    }

    #[test]
    fn test_apply_security_headers_respects_app_cache_control() {
        // App explicitly sets Cache-Control — should not be overridden
        let mut headers = HashMap::new();
        headers.insert(
            "Cache-Control".to_string(),
            Value::String("max-age=3600".to_string()),
        );
        let mut response = HashMap::new();
        response.insert("status".to_string(), Value::Int(200));
        response.insert("headers".to_string(), Value::Map(headers));
        response.insert("body".to_string(), Value::String("hello".to_string()));

        apply_security_headers(&mut response);

        let headers = match response.get("headers") {
            Some(Value::Map(h)) => h,
            _ => panic!("Expected headers map"),
        };
        // The original mixed-case key should still have the app's value
        assert_value_string(
            headers
                .get("Cache-Control")
                .expect("Cache-Control should still be set"),
            "max-age=3600",
        );
        // And no duplicate lowercase key should be added
        assert!(
            headers.get("cache-control").is_none(),
            "Should not add duplicate lowercase cache-control"
        );
    }

    #[test]
    fn sync_body_reader_preserves_a_small_body_at_the_largest_valid_limit() {
        let req = tiny_http::TestRequest::new().with_body("ok");
        let value =
            process_request_with_limit(&mut req.into(), HashMap::new(), usize::MAX).unwrap();
        let Value::Map(map) = value else {
            panic!("expected request map")
        };
        assert_eq!(get_map_string(&map, "body"), "ok");
    }

    #[test]
    fn test_parse_size_reads_suffixes_and_refuses_what_it_cannot_count() {
        assert_eq!(parse_size("2048"), Some(2048));
        assert_eq!(parse_size("2048B"), Some(2048));
        assert_eq!(parse_size("500KB"), Some(500 * 1024));
        assert_eq!(parse_size(" 10mb "), Some(10 * 1024 * 1024));
        assert_eq!(parse_size("1GB"), Some(1024 * 1024 * 1024));
        assert_eq!(parse_size("0"), Some(0));
        assert_eq!(parse_size("64MiB"), None);
        assert_eq!(parse_size("1.5GB"), None);

        // The largest count each unit can hold, and one more. Unchecked, the
        // second of each pair wraps: to zero for these three.
        let most = usize::MAX;
        for (suffix, unit) in [
            ("KB", 1024usize),
            ("MB", 1024 * 1024),
            ("GB", 1024 * 1024 * 1024),
        ] {
            let fits = most / unit;
            assert_eq!(parse_size(&format!("{fits}{suffix}")), Some(fits * unit));
            assert_eq!(parse_size(&format!("{}{suffix}", fits + 1)), None);
            assert_eq!(parse_size(&format!("{most}{suffix}")), None);
        }
    }

    #[test]
    fn test_request_to_value_limits_body_bytes_to_multipart() {
        let request = tiny_http::TestRequest::new()
            .with_header("content-type: application/json".parse().unwrap())
            .with_body("{}");
        let (value, _request) = process_request(request.into(), HashMap::new()).unwrap();
        match value {
            Value::Map(map) => match map.get("body_bytes") {
                Some(Value::Array(bytes)) => assert!(bytes.is_empty()),
                other => panic!("Expected empty body_bytes array, got {:?}", other),
            },
            other => panic!("Expected request map, got {:?}", other),
        }

        let body = "--ntnt-boundary--\r\n";
        let request = tiny_http::TestRequest::new()
            .with_header(
                "content-type: multipart/form-data; boundary=ntnt-boundary"
                    .parse()
                    .unwrap(),
            )
            .with_body(body);
        let (value, _request) = process_request(request.into(), HashMap::new()).unwrap();
        match value {
            Value::Map(map) => match map.get("body_bytes") {
                Some(value) => assert_eq!(value.as_packed_bytes(), Some(body.as_bytes())),
                other => panic!("Expected populated body_bytes array, got {:?}", other),
            },
            other => panic!("Expected request map, got {:?}", other),
        }
    }

    // ===========================================
    // Multipart Upload Tests
    // ===========================================

    #[test]
    fn test_parse_multipart_preserves_binary_file_bytes() {
        let boundary = "ntnt-boundary";
        let mut binary = vec![0, 159, 146, 150, 255, b'\r', b'\n', 1, 2, 3, b'-', b'-'];
        // A raw delimiter-looking sequence inside the file content must not split
        // the part unless it is framed as a multipart boundary line.
        binary.extend_from_slice(b"xx--ntnt-boundaryyy");
        let mut body = Vec::new();
        body.extend_from_slice(format!("--{}\r\n", boundary).as_bytes());
        body.extend_from_slice(b"Content-Disposition: form-data; name=\"title\"\r\n\r\n");
        body.extend_from_slice(b"hello");
        body.extend_from_slice(format!("\r\n--{}\r\n", boundary).as_bytes());
        body.extend_from_slice(
            b"Content-Disposition: form-data; name=\"photo\"; filename=\"test.png\"\r\n",
        );
        body.extend_from_slice(b"Content-Type: image/png\r\n\r\n");
        body.extend_from_slice(&binary);
        body.extend_from_slice(format!("\r\n--{}--\r\n", boundary).as_bytes());

        let fields = parse_multipart_body(&body, boundary).unwrap();
        assert_eq!(fields.len(), 2);
        assert_value_string(fields.get("title").unwrap(), "hello");

        let file = match fields.get("photo") {
            Some(Value::Map(map)) => map,
            other => panic!("Expected photo file map, got {:?}", other),
        };
        assert_eq!(get_map_string(file, "filename"), "test.png");
        assert_eq!(get_map_string(file, "content_type"), "image/png");
        assert_eq!(get_map_int(file, "size"), binary.len() as i64);

        let parsed_bytes =
            value_array_to_bytes(file.get("data_bytes").unwrap(), "data_bytes").unwrap();
        assert!(matches!(parsed_bytes, Cow::Borrowed(_)));
        assert_eq!(parsed_bytes, binary);
    }

    #[test]
    fn multipart_manual_arrays_still_validate_each_byte() {
        let bytes = Value::array(vec![Value::Int(0), Value::Int(255)]);
        assert_eq!(
            value_array_to_bytes(&bytes, "body_bytes").unwrap().as_ref(),
            &[0, 255]
        );
        let invalid = Value::array(vec![Value::Int(1), Value::Int(256)]);
        assert_eq!(
            value_array_to_bytes(&invalid, "data_bytes").unwrap_err(),
            "data_bytes[1] byte 256 is outside 0..255"
        );
    }

    #[test]
    fn test_parse_multipart_handles_adjacent_boundaries_without_panic() {
        let body = b"--X\r\n--X\r\n--X--\r\n";
        let fields = parse_multipart_body(body, "X").expect("adjacent boundaries should parse");
        assert!(fields.is_empty());
    }

    #[test]
    fn test_save_upload_writes_data_bytes_exactly() {
        let binary = vec![0, 159, 146, 150, 255, b'\r', b'\n', 1, 2, 3];
        let mut file_map = HashMap::new();
        file_map.insert(
            "filename".to_string(),
            Value::String("upload.bin".to_string()),
        );
        file_map.insert("data_bytes".to_string(), bytes_to_value_array(&binary));

        let path =
            std::env::temp_dir().join(format!("ntnt-save-upload-{}.bin", uuid::Uuid::new_v4()));
        let path_string = path.to_string_lossy().to_string();

        let module = init();
        let save_upload = match module.get("save_upload").unwrap() {
            Value::NativeFunction { func, .. } => *func,
            other => panic!("Expected save_upload native function, got {:?}", other),
        };

        let result = save_upload(&[Value::Map(file_map), Value::String(path_string)]).unwrap();
        match result {
            Value::EnumValue {
                variant, values, ..
            } => {
                assert_eq!(variant, "Ok");
                match values.first() {
                    Some(Value::Int(n)) => assert_eq!(*n, binary.len() as i64),
                    other => panic!("Expected byte count, got {:?}", other),
                }
            }
            other => panic!("Expected Result::Ok, got {:?}", other),
        }

        let saved = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(saved, binary);
    }

    // ===========================================
    // CSP Config Tests
    // ===========================================

    #[test]
    fn test_csp_config_default() {
        let csp = CspConfig::default();
        assert!(!csp.report_only);
        assert_eq!(csp.directives.get("default-src").unwrap(), "'self'");
        assert_eq!(csp.directives.get("script-src").unwrap(), "'self'");
        assert_eq!(csp.directives.get("frame-ancestors").unwrap(), "'none'");
    }

    #[test]
    fn test_csp_config_to_header_value() {
        let mut csp = CspConfig {
            directives: HashMap::new(),
            report_only: false,
        };
        csp.directives
            .insert("default-src".to_string(), "'self'".to_string());
        csp.directives.insert(
            "script-src".to_string(),
            "'self' 'unsafe-inline'".to_string(),
        );

        let header = csp.to_header_value();
        // Sorted alphabetically
        assert_eq!(
            header,
            "default-src 'self'; script-src 'self' 'unsafe-inline'"
        );
    }

    #[test]
    fn test_csp_config_header_name() {
        let mut csp = CspConfig::default();
        assert_eq!(csp.header_name(), "content-security-policy");

        csp.report_only = true;
        assert_eq!(csp.header_name(), "content-security-policy-report-only");
    }

    #[test]
    fn test_csp_config_from_value() {
        let mut options = HashMap::new();
        options.insert(
            "script-src".to_string(),
            Value::String("'self' 'unsafe-inline' https://cdn.example.com".to_string()),
        );
        options.insert("report_only".to_string(), Value::Bool(true));

        let csp = CspConfig::from_value(&options);
        assert!(csp.report_only);
        // Custom directive overrides default
        assert_eq!(
            csp.directives.get("script-src").unwrap(),
            "'self' 'unsafe-inline' https://cdn.example.com"
        );
        // Default directives preserved
        assert_eq!(csp.directives.get("default-src").unwrap(), "'self'");
    }

    #[test]
    fn test_csp_config_apply_to_response() {
        let csp = CspConfig {
            directives: {
                let mut d = HashMap::new();
                d.insert("default-src".to_string(), "'self'".to_string());
                d
            },
            report_only: false,
        };

        let mut response = HashMap::new();
        response.insert("headers".to_string(), Value::Map(HashMap::new()));
        csp.apply_to_response(&mut response);

        let headers = match response.get("headers") {
            Some(Value::Map(h)) => h,
            _ => panic!("Expected headers map"),
        };
        assert_value_string(
            headers
                .get("content-security-policy")
                .expect("CSP header should be set"),
            "default-src 'self'",
        );
    }

    #[test]
    fn test_csp_config_does_not_override_app_csp() {
        let csp = CspConfig::default();

        let mut headers = HashMap::new();
        headers.insert(
            "content-security-policy".to_string(),
            Value::String("default-src 'none'".to_string()),
        );
        let mut response = HashMap::new();
        response.insert("headers".to_string(), Value::Map(headers));
        csp.apply_to_response(&mut response);

        let headers = match response.get("headers") {
            Some(Value::Map(h)) => h,
            _ => panic!("Expected headers map"),
        };
        // App's CSP should be preserved, not overridden
        assert_value_string(
            headers.get("content-security-policy").unwrap(),
            "default-src 'none'",
        );
    }
}

/// Immutable options for one HTTP listener; fixture mode never changes security policy.
#[derive(Debug, Clone, Default)]
pub struct ListenOptions {
    pub host: Option<std::net::IpAddr>,
    pub readiness: bool,
    pub fixture: bool,
    pub headers: FixtureHeaders,
    pub(crate) realtime: crate::stdlib::realtime::Limits,
    pub(crate) realtime_configured: bool,
}
#[derive(Debug, Clone, Copy, Default)]
pub struct FixtureHeaders {
    pub suppress_server: bool,
    pub suppress_cache_control: bool,
}
impl ListenOptions {
    pub fn parse(value: Option<&Value>) -> Result<Self> {
        let mut options = Self::default();
        if let Some(value) = value {
            let Value::Map(map) = value else {
                return Err(IntentError::type_error("listen options must be Map"));
            };
            for (key, value) in map {
                match (key.as_str(), value) {
                    ("host", Value::String(s)) => {
                        options.host = Some(s.parse().map_err(|_| {
                            IntentError::type_error("listen host must be literal IP")
                        })?)
                    }
                    ("readiness", Value::String(s)) if s == "none" || s == "json" => {
                        options.readiness = s == "json"
                    }
                    ("fixture", Value::Bool(b)) => options.fixture = *b,
                    ("realtime", value) => {
                        options.realtime = crate::stdlib::realtime::Limits::parse(value)?;
                        options.realtime_configured = true;
                    }
                    ("suppress_server_header", Value::Bool(b)) => {
                        options.headers.suppress_server = *b
                    }
                    ("suppress_cache_control", Value::Bool(b)) => {
                        options.headers.suppress_cache_control = *b
                    }
                    _ => {
                        return Err(IntentError::type_error(format!(
                            "invalid listen option: {key}"
                        )))
                    }
                }
            }
        }
        if !options.fixture
            && (options.headers.suppress_server || options.headers.suppress_cache_control)
        {
            return Err(IntentError::type_error(
                "header suppression requires fixture=true",
            ));
        }
        Ok(options)
    }
    pub fn address(&self, port: u16, test_port: Option<u16>) -> Result<std::net::SocketAddr> {
        use std::net::{IpAddr, Ipv4Addr, SocketAddr};
        if (self.fixture || test_port.is_some()) && self.host.is_some_and(|h| !h.is_loopback()) {
            return Err(IntentError::type_error(
                "fixture/test listen requires loopback host",
            ));
        }
        let host = if test_port.is_some() {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        } else {
            self.host.unwrap_or(if self.fixture {
                IpAddr::V4(Ipv4Addr::LOCALHOST)
            } else {
                IpAddr::V4(Ipv4Addr::UNSPECIFIED)
            })
        };
        let port = test_port.unwrap_or_else(|| {
            std::env::var("NTNT_LISTEN_PORT")
                .ok()
                .and_then(|p| p.parse().ok())
                .unwrap_or(port)
        });
        Ok(SocketAddr::new(host, port))
    }
}
pub fn emit_readiness(addr: std::net::SocketAddr) -> Result<()> {
    write_readiness(&mut std::io::stdout().lock(), addr)
        .map_err(|e| IntentError::runtime_error(format!("readiness: {e}")))
}
fn write_readiness(
    writer: &mut impl std::io::Write,
    addr: std::net::SocketAddr,
) -> std::io::Result<()> {
    writeln!(
        writer,
        "NTNT_READY {}",
        serde_json::json!({"host": addr.ip().to_string(), "port": addr.port()})
    )?;
    writer.flush()
}

/// Filters tiny_http's serialized headers (including dependency-inserted Server),
/// then streams body bytes unchanged. No request parsing or alternate framing.
struct HeaderFilter<W> {
    writer: W,
    pending: Vec<u8>,
    headers: FixtureHeaders,
    complete: bool,
}
impl<W: std::io::Write> std::io::Write for HeaderFilter<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.complete {
            return self.writer.write(bytes);
        }
        for (i, byte) in bytes.iter().enumerate() {
            if self.pending.len() == 65536 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "response headers exceed 64 KiB",
                ));
            }
            self.pending.push(*byte);
            if self.pending.ends_with(b"\r\n\r\n") {
                for line in self.pending.split_inclusive(|b| *b == b'\n') {
                    let name = line.split(|b| *b == b':').next().unwrap_or_default();
                    if (self.headers.suppress_server && name.eq_ignore_ascii_case(b"server"))
                        || (self.headers.suppress_cache_control
                            && name.eq_ignore_ascii_case(b"cache-control"))
                    {
                        continue;
                    }
                    self.writer.write_all(line)?;
                }
                self.pending.clear();
                self.complete = true;
                self.writer.write_all(&bytes[i + 1..])?;
                return Ok(bytes.len());
            }
        }
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.writer.flush()
    }
}
fn emit_response<R: std::io::Read>(
    request: tiny_http::Request,
    mut response: tiny_http::Response<R>,
    headers: FixtureHeaders,
    defaults: &[tiny_http::Header],
) -> Result<()> {
    use std::io::Write;
    for header in defaults {
        if !response.headers().iter().any(|h| h.field == header.field) {
            response.add_header(header.clone());
        }
    }
    let result = if !headers.suppress_server && !headers.suppress_cache_control {
        request.respond(response)
    } else {
        let version = request.http_version().clone();
        let request_headers = request.headers().to_vec();
        let head = request.method() == &tiny_http::Method::Head;
        let mut filter = HeaderFilter {
            writer: request.into_writer(),
            pending: Vec::new(),
            headers,
            complete: false,
        };
        response
            .raw_print(&mut filter, version, &request_headers, head, None)
            .and_then(|()| {
                if !filter.complete {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "incomplete response headers",
                    ));
                }
                filter.flush()
            })
    };
    result.map_err(|e| IntentError::runtime_error(format!("Failed to send response: {e}")))
}

#[cfg(test)]
mod listener_option_tests {
    use super::*;
    use std::io::{self, Write};
    #[test]
    fn fragmented_header_filter_caps_headers_and_preserves_body() {
        let mut filter = HeaderFilter {
            writer: Vec::new(),
            pending: Vec::new(),
            headers: FixtureHeaders {
                suppress_server: true,
                suppress_cache_control: true,
            },
            complete: false,
        };
        let wire=b"HTTP/1.1 200 OK\r\nServer: tiny-http\r\ncAcHe-CoNtRoL: no-cache\r\nX-Keep: true\r\n\r\n\0\xff\r\n";
        for byte in wire {
            filter.write_all(&[*byte]).unwrap();
        }
        assert_eq!(
            filter.writer,
            b"HTTP/1.1 200 OK\r\nX-Keep: true\r\n\r\n\0\xff\r\n"
        );
        let mut filter = HeaderFilter {
            writer: Vec::new(),
            pending: Vec::new(),
            headers: FixtureHeaders::default(),
            complete: false,
        };
        assert!(filter.write_all(&vec![b'x'; 65537]).is_err());
        assert!(filter.writer.is_empty());
    }
    struct FlushFailure;
    impl Write for FlushFailure {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::other("injected flush"))
        }
    }
    #[test]
    fn readiness_and_response_flush_failures_propagate() {
        assert!(write_readiness(&mut FlushFailure, "127.0.0.1:1234".parse().unwrap()).is_err());
        let mut filter = HeaderFilter {
            writer: FlushFailure,
            pending: Vec::new(),
            headers: FixtureHeaders::default(),
            complete: false,
        };
        filter
            .write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
            .unwrap();
        assert!(filter.flush().is_err());
    }
}
