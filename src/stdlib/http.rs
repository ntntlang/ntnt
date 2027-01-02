//! std/http module - HTTP client for making requests
//!
//! # API
//!
//! - `fetch(url)` - Simple GET request
//! - `fetch(options)` - Full request with options map
//! - `download(url, path)` - Download file to disk
//! - `Cache(ttl)` - Create a response cache
//!
//! Requests containing `Secret` values require HTTPS. `APP_ENV=development`
//! permits direct plain HTTP only for `localhost` and loopback IP addresses.
//!
//! # Options for fetch()
//!
//! - `url`: Request URL (required when using options map)
//! - `method`: HTTP method (GET, POST, PUT, DELETE, PATCH, HEAD)
//! - `headers`: Map of headers
//! - `body`: Raw body string
//! - `body_file`: Stream a file with its Content-Length (fetch only)
//! - `json`: JSON body (auto-serializes and sets Content-Type)
//! - `form`: Form data (URL-encoded)
//! - `auth`: Map with `user` and `pass` for Basic auth
//! - `cookies`: Map of cookies to send
//! - `timeout`: Timeout in seconds (default: 30)
//! - `redirect`: follow (default), manual, or error
//! - `follow_redirects`: Boolean alias (true = follow, false = manual)
//! - `max_redirects`: Maximum followed edges (default: 5, allowed: 1..10)

mod probe;

use crate::error::IntentError;
use crate::interpreter::Value;
use crate::stdlib::json::intent_value_to_json_expose;
use base64::Engine;
use reqwest::header::{AUTHORIZATION, COOKIE, SET_COOKIE};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

type Result<T> = std::result::Result<T, IntentError>;

// =============================================================================
// SSRF Protection Configuration
// =============================================================================

/// SSRF protection policy for `fetch()`, captured from the host environment
/// before application code runs (see `crate::stdlib::capture_host_policy`).
#[derive(Debug, Clone)]
struct SsrfConfig {
    // App configuration may tighten the host's development exemption, never grant it.
    oauth_loopback_http: bool,
    /// Whether SSRF protection is enabled (default: true)
    enabled: bool,
    /// Allow localhost requests (default: false in production, true in development)
    allow_localhost: bool,
    /// `NTNT_ALLOW_LOCALHOST` was unset, so `allow_localhost` is the mode
    /// default. A production mode selected after startup (for example through
    /// `load_env`) still blocks loopback; a later mode change never loosens it.
    localhost_follows_mode: bool,
    /// Allow private IP ranges (default: false)
    allow_private: bool,
    /// Additional blocked hosts (comma-separated in env var), canonicalized
    blocked_hosts: Vec<CanonicalHost>,
}

impl SsrfConfig {
    fn from_environment(var: impl Fn(&str) -> Option<String>) -> Self {
        let production_mode = var("NTNT_ENV").is_some_and(|v| is_production_mode(&v));
        let explicit_localhost =
            var("NTNT_ALLOW_LOCALHOST").map(|v| v == "1" || v.to_lowercase() == "true");

        SsrfConfig {
            oauth_loopback_http: !production_mode
                && var("APP_ENV").is_some_and(|v| v.eq_ignore_ascii_case("development")),
            enabled: var("NTNT_SSRF_PROTECTION")
                .map(|v| v != "0" && v.to_lowercase() != "false")
                .unwrap_or(true), // Enabled by default
            // Allow in dev, block in prod
            allow_localhost: explicit_localhost.unwrap_or(!production_mode),
            localhost_follows_mode: explicit_localhost.is_none(),
            allow_private: var("NTNT_ALLOW_PRIVATE_IPS")
                .map(|v| v == "1" || v.to_lowercase() == "true")
                .unwrap_or(false), // Blocked by default
            blocked_hosts: var("NTNT_BLOCKED_HOSTS")
                .map(|v| {
                    v.split(',')
                        .filter_map(CanonicalHost::from_configured)
                        .collect()
                })
                .unwrap_or_default(),
        }
    }

    /// Loopback allowance for one request. `production_now` is the live
    /// `NTNT_ENV`; it can only tighten the captured policy.
    fn allows_localhost(&self, production_now: bool) -> bool {
        self.allow_localhost && !(self.localhost_follows_mode && production_now)
    }
}

fn is_production_mode(value: &str) -> bool {
    value == "production" || value == "prod"
}

fn production_mode_now() -> bool {
    std::env::var("NTNT_ENV").is_ok_and(|value| is_production_mode(&value))
}

/// Global SSRF configuration, captured once from the host environment.
static SSRF_CONFIG: OnceLock<SsrfConfig> = OnceLock::new();

/// Captures the `fetch()` SSRF policy on the first call in this process.
/// `crate::stdlib::capture_host_policy` makes that call before any
/// application code is evaluated, so `load_env` cannot change it.
pub(crate) fn capture_host_policy() {
    get_ssrf_config();
}

fn get_ssrf_config() -> &'static SsrfConfig {
    SSRF_CONFIG.get_or_init(|| SsrfConfig::from_environment(|key| std::env::var(key).ok()))
}

/// Check if an IP address is private/internal
fn is_private_ip(ip: &IpAddr) -> bool {
    super::ip_ranges::is_reserved(*ip)
        || match ip {
            IpAddr::V4(ipv4) => {
                // Loopback (127.0.0.0/8)
                ipv4.is_loopback()
            // Private ranges
            || ipv4.is_private()
            // Link-local (169.254.0.0/16) - includes AWS metadata endpoint
            || ipv4.is_link_local()
            // Documentation (192.0.2.0/24, 198.51.100.0/24, 203.0.113.0/24)
            || is_documentation_ipv4(ipv4)
            // Broadcast
            || ipv4.is_broadcast()
            // Unspecified (0.0.0.0)
            || ipv4.is_unspecified()
            }
            IpAddr::V6(ipv6) => {
                // Loopback (::1)
                ipv6.is_loopback()
            // Unspecified (::)
            || ipv6.is_unspecified()
            // IPv4-mapped addresses (check the embedded IPv4)
            || ipv6.to_ipv4_mapped().map(|v4| is_private_ip(&IpAddr::V4(v4))).unwrap_or(false)
            // Unique local (fc00::/7)
            || is_unique_local_ipv6(ipv6)
            // Link-local (fe80::/10)
            || is_link_local_ipv6(ipv6)
            }
        }
}

fn is_documentation_ipv4(ip: &Ipv4Addr) -> bool {
    let octets = ip.octets();
    // TEST-NET-1: 192.0.2.0/24
    (octets[0] == 192 && octets[1] == 0 && octets[2] == 2)
    // TEST-NET-2: 198.51.100.0/24
    || (octets[0] == 198 && octets[1] == 51 && octets[2] == 100)
    // TEST-NET-3: 203.0.113.0/24
    || (octets[0] == 203 && octets[1] == 0 && octets[2] == 113)
}

fn is_unique_local_ipv6(ip: &Ipv6Addr) -> bool {
    // fc00::/7 - unique local addresses
    let segments = ip.segments();
    (segments[0] & 0xfe00) == 0xfc00
}

fn is_link_local_ipv6(ip: &Ipv6Addr) -> bool {
    // fe80::/10 - link-local addresses
    let segments = ip.segments();
    (segments[0] & 0xffc0) == 0xfe80
}

/// Cloud metadata services (common SSRF targets).
const METADATA_HOSTNAMES: [&str; 2] = [
    "metadata.google.internal", // GCP
    "metadata.goog",            // GCP
];
const METADATA_IPV4: [Ipv4Addr; 2] = [
    Ipv4Addr::new(169, 254, 169, 254), // AWS, GCP, Azure metadata
    Ipv4Addr::new(169, 254, 170, 2),   // AWS ECS task metadata
];
const METADATA_IPV6: Ipv6Addr = Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254); // AWS IPv6 metadata

/// Whether `ip` is a cloud metadata endpoint, including the IPv4-mapped
/// (`::ffff:a.b.c.d`) and IPv4-compatible (`::a.b.c.d`) spellings of the IPv4
/// endpoints.
fn is_metadata_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => METADATA_IPV4.contains(&ip),
        IpAddr::V6(ip) => {
            ip == METADATA_IPV6 || ip.to_ipv4().is_some_and(|ip| METADATA_IPV4.contains(&ip))
        }
    }
}

/// A destination host in comparable form: DNS names are lowercase without
/// trailing dots, and IP literals are addresses (IPv4-mapped IPv6 folded to
/// IPv4), so equivalent spellings compare equal.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CanonicalHost {
    Name(String),
    Ip(IpAddr),
}

impl CanonicalHost {
    /// `host` as returned by `Url::host_str`, which has already applied WHATWG
    /// host parsing (IDNA mapping, case folding, numeric IPv4 forms, IPv6
    /// compression).
    fn from_url_host(host: &str) -> Self {
        let literal = host
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
            .unwrap_or(host);
        match literal.parse::<IpAddr>() {
            Ok(ip) => Self::Ip(super::ip_ranges::destination(ip)),
            Err(_) => Self::Name(host.trim_end_matches('.').to_ascii_lowercase()),
        }
    }

    /// One `NTNT_BLOCKED_HOSTS` entry, normalized the same way as URL hosts.
    fn from_configured(entry: &str) -> Option<Self> {
        let entry = entry.trim();
        let literal = entry
            .strip_prefix('[')
            .and_then(|entry| entry.strip_suffix(']'))
            .unwrap_or(entry);
        if let Ok(ip) = literal.parse::<IpAddr>() {
            return Some(Self::Ip(super::ip_ranges::destination(ip)));
        }
        // Only a bare host is run through the URL host parser; anything with
        // URL syntax keeps its literal spelling, as before.
        let bare = !entry.is_empty()
            && !entry.contains(|c: char| {
                matches!(c, ':' | '/' | '\\' | '@' | '?' | '#') || c.is_whitespace()
            });
        let parsed = bare
            .then(|| reqwest::Url::parse(&format!("http://{entry}/")).ok())
            .flatten()
            .and_then(|url| url.host_str().map(Self::from_url_host));
        match parsed.unwrap_or_else(|| Self::Name(entry.trim_end_matches('.').to_lowercase())) {
            Self::Name(name) if name.is_empty() => None,
            host => Some(host),
        }
    }

    fn is_cloud_metadata(&self) -> bool {
        match self {
            Self::Name(name) => METADATA_HOSTNAMES.contains(&name.as_str()),
            Self::Ip(ip) => is_metadata_ip(*ip),
        }
    }

    /// Whether this blocked entry denies `host`: the same address, the same
    /// name, or a subdomain of the name.
    fn blocks(&self, host: &CanonicalHost) -> bool {
        match (self, host) {
            (Self::Ip(blocked), Self::Ip(host)) => blocked == host,
            (Self::Name(blocked), Self::Name(host)) => {
                host == blocked
                    || host
                        .strip_suffix(blocked.as_str())
                        .is_some_and(|prefix| prefix.ends_with('.'))
            }
            _ => false,
        }
    }
}

#[derive(Debug)]
struct ValidatedHttpTarget {
    host: String,
    addresses: Vec<SocketAddr>,
}

/// Resolves `host:port` for SSRF validation; IP literals parse without DNS.
type ResolveHost<'a> = &'a dyn Fn(&str, u16) -> std::io::Result<Vec<SocketAddr>>;

fn resolve_with_system_dns(host: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
    format!("{}:{}", host, port)
        .to_socket_addrs()
        .map(Iterator::collect)
}

/// Validate and resolve a URL for SSRF protection.
/// The returned addresses are safe to pin into the HTTP client, closing the gap
/// between validation-time DNS and connection-time DNS.
fn validated_http_target(url: &str) -> std::result::Result<Option<ValidatedHttpTarget>, String> {
    validated_http_target_with(
        get_ssrf_config(),
        production_mode_now(),
        url,
        &resolve_with_system_dns,
    )
}

fn validated_http_target_with(
    config: &SsrfConfig,
    production_now: bool,
    url: &str,
    resolve: ResolveHost<'_>,
) -> std::result::Result<Option<ValidatedHttpTarget>, String> {
    // If protection is disabled, allow everything without overriding resolution.
    if !config.enabled {
        return Ok(None);
    }

    // Parse the URL
    let parsed = match reqwest::Url::parse(url) {
        Ok(u) => u,
        Err(_) => return Err("Invalid URL format".to_string()),
    };

    // Only allow http and https schemes
    match parsed.scheme() {
        "http" | "https" => {}
        scheme => return Err(format!("Blocked URL scheme: {}", scheme)),
    }

    // Get the host. This exact spelling is the key the client pins below;
    // policy comparisons use its canonical form.
    let host = match parsed.host_str() {
        Some(h) => h.to_lowercase(),
        None => return Err("URL has no host".to_string()),
    };
    let canonical = CanonicalHost::from_url_host(&host);

    // Check blocked hosts list
    if config
        .blocked_hosts
        .iter()
        .any(|blocked| blocked.blocks(&canonical))
    {
        return Err(format!("Host '{}' is blocked", host));
    }

    // Block cloud metadata endpoints explicitly (common SSRF targets)
    if canonical.is_cloud_metadata() {
        return Err("Cloud metadata endpoint blocked for security".to_string());
    }

    // Resolve the hostname to IP addresses and check each one
    let port = parsed
        .port()
        .unwrap_or(if parsed.scheme() == "https" { 443 } else { 80 });

    // Resolve once, validate every address, and return this exact set to the
    // client builder so connection-time DNS cannot rebind the target.
    let addrs: Vec<SocketAddr> = match resolve(&host, port) {
        Ok(addrs) => addrs,
        Err(_) => return Err(format!("Could not resolve hostname: {}", host)),
    };
    validate_resolved_addresses(config, production_now, host, addrs).map(Some)
}

fn validate_resolved_addresses(
    config: &SsrfConfig,
    production_now: bool,
    host: String,
    addrs: Vec<SocketAddr>,
) -> std::result::Result<ValidatedHttpTarget, String> {
    if addrs.is_empty() {
        return Err(format!("Could not resolve hostname: {}", host));
    }

    let allow_localhost = config.allows_localhost(production_now);
    // Check all resolved IPs.
    for address in &addrs {
        // Every rule applies to the address the request really reaches.
        let ip = super::ip_ranges::destination(address.ip());

        // Metadata endpoints are denied on every resolved address of every
        // request and redirect hop, before and independent of the loopback and
        // private-network allowances (a DNS name can point at them).
        if is_metadata_ip(ip) {
            return Err("Cloud metadata endpoint blocked for security".to_string());
        }

        // A blocked address stays blocked behind any DNS name.
        let resolved = CanonicalHost::Ip(ip);
        if config
            .blocked_hosts
            .iter()
            .any(|blocked| blocked.blocks(&resolved))
        {
            return Err(format!("Host '{}' is blocked", host));
        }

        let is_loopback = super::ip_ranges::is_this_machine(ip);
        let is_private = is_private_ip(&ip);

        // Check localhost
        if is_loopback && !allow_localhost {
            return Err(format!(
                "Localhost requests blocked ({}). Set NTNT_ALLOW_LOCALHOST=true to allow.",
                ip
            ));
        }

        // Check private IPs
        if is_private && !is_loopback && !config.allow_private {
            return Err(format!(
                "Private IP address blocked ({}). Set NTNT_ALLOW_PRIVATE_IPS=true to allow.",
                ip
            ));
        }
    }

    Ok(ValidatedHttpTarget {
        host,
        addresses: addrs,
    })
}

/// Cached raw response data (thread-safe, no Value references)
#[derive(Clone)]
struct CachedResponse {
    status: u16,
    status_text: String,
    headers: HashMap<String, String>,
    body: String,
    url: String,
    redirected: bool,
    cookies: HashMap<String, String>,
}

/// Cached response entry
struct CacheEntry {
    response: CachedResponse,
    expires_at: Instant,
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct CacheKey {
    url: String,
    mode: RedirectMode,
    limit: usize,
}

/// Response cache with TTL
struct ResponseCache {
    entries: HashMap<CacheKey, CacheEntry>,
    default_ttl: Duration,
}

impl ResponseCache {
    fn new(ttl_seconds: u64) -> Self {
        ResponseCache {
            entries: HashMap::new(),
            default_ttl: Duration::from_secs(ttl_seconds),
        }
    }

    fn get(&mut self, key: &CacheKey) -> Option<CachedResponse> {
        if let Some(entry) = self.entries.get(key) {
            if Instant::now() < entry.expires_at {
                return Some(entry.response.clone());
            }
            // Expired - remove it
            self.entries.remove(key);
        }
        None
    }

    fn set(&mut self, key: CacheKey, response: CachedResponse, ttl: Option<Duration>) {
        let ttl = ttl.unwrap_or(self.default_ttl);
        self.entries.insert(
            key,
            CacheEntry {
                response,
                expires_at: Instant::now() + ttl,
            },
        );
    }

    fn delete(&mut self, key: &str) {
        self.entries.retain(|identity, _| identity.url != key);
    }

    fn clear(&mut self) {
        self.entries.clear();
    }
}

// Global cache registry - stores caches by ID
lazy_static::lazy_static! {
    static ref CACHE_REGISTRY: Mutex<HashMap<u64, ResponseCache>> = Mutex::new(HashMap::new());
    static ref CACHE_COUNTER: Mutex<u64> = Mutex::new(0);
}

fn get_next_cache_id() -> u64 {
    let mut counter = CACHE_COUNTER.lock().unwrap();
    *counter += 1;
    *counter
}

/// Convert CachedResponse to Value
fn cached_response_to_value(resp: &CachedResponse) -> Value {
    let mut response_map = HashMap::new();

    response_map.insert("status".to_string(), Value::Int(resp.status as i64));
    response_map.insert(
        "status_text".to_string(),
        Value::String(resp.status_text.clone()),
    );

    let mut headers_map = HashMap::new();
    for (k, v) in &resp.headers {
        headers_map.insert(k.clone(), Value::String(v.clone()));
    }
    response_map.insert("headers".to_string(), Value::Map(headers_map));

    response_map.insert("body".to_string(), Value::String(resp.body.clone()));
    response_map.insert(
        "ok".to_string(),
        Value::Bool((200..300).contains(&resp.status)),
    );
    response_map.insert("url".to_string(), Value::String(resp.url.clone()));
    response_map.insert("redirected".to_string(), Value::Bool(resp.redirected));

    if !resp.cookies.is_empty() {
        let mut cookies_map = HashMap::new();
        for (k, v) in &resp.cookies {
            cookies_map.insert(k.clone(), Value::String(v.clone()));
        }
        response_map.insert("cookies".to_string(), Value::Map(cookies_map));
    }

    Value::Map(response_map)
}

fn cache_fetch(cache_id: u64, url: &str, opts: Option<&HashMap<String, Value>>) -> Result<Value> {
    if opts.is_some_and(|options| options.contains_key("body_file")) {
        return Err(IntentError::type_error(
            "cache_fetch() cannot cache body_file requests, use fetch() directly",
        ));
    }
    if opts.is_some_and(|options| options.values().any(Value::contains_secret)) {
        return Err(IntentError::type_error(
            "cache_fetch() cannot cache responses for secret-bearing requests; use fetch() directly"
                .to_string(),
        ));
    }

    let empty = HashMap::new();
    let policy = RedirectPolicy::parse(opts.unwrap_or(&empty))?;
    if policy.expired()? {
        return Ok(Value::err(Value::String("HTTP chain timeout".into())));
    }
    if policy.bounded() {
        if let Err(error) = redirect_url(url) {
            return Ok(Value::err(Value::String(error)));
        }
    }
    let key = CacheKey {
        url: url.into(),
        mode: policy.mode,
        limit: policy.limit,
    };
    // Check cache first
    {
        let mut registry = CACHE_REGISTRY.lock().unwrap();
        if let Some(cache) = registry.get_mut(&cache_id) {
            if let Some(cached) = cache.get(&key) {
                let resp_value = cached_response_to_value(&cached);
                return Ok(Value::ok(resp_value));
            }
        }
    }

    // Fetch from network
    let result = match opts {
        Some(o) => http_fetch(o)?,
        None => http_get(url)?,
    };

    // Cache successful responses
    if let Value::EnumValue {
        variant, values, ..
    } = &result
    {
        if variant == "Ok" && !values.is_empty() {
            if let Value::Map(resp_map) = &values[0] {
                // Extract data from the response Value to create a CachedResponse
                let cached = CachedResponse {
                    status: resp_map
                        .get("status")
                        .and_then(|v| {
                            if let Value::Int(i) = v {
                                Some(*i as u16)
                            } else {
                                None
                            }
                        })
                        .unwrap_or(0),
                    status_text: resp_map
                        .get("status_text")
                        .and_then(|v| {
                            if let Value::String(s) = v {
                                Some(s.clone())
                            } else {
                                None
                            }
                        })
                        .unwrap_or_default(),
                    headers: resp_map
                        .get("headers")
                        .and_then(|v| {
                            if let Value::Map(m) = v {
                                Some(
                                    m.iter()
                                        .filter_map(|(k, v)| {
                                            if let Value::String(s) = v {
                                                Some((k.clone(), s.clone()))
                                            } else {
                                                None
                                            }
                                        })
                                        .collect(),
                                )
                            } else {
                                None
                            }
                        })
                        .unwrap_or_default(),
                    body: resp_map
                        .get("body")
                        .and_then(|v| {
                            if let Value::String(s) = v {
                                Some(s.clone())
                            } else {
                                None
                            }
                        })
                        .unwrap_or_default(),
                    url: resp_map
                        .get("url")
                        .and_then(|v| {
                            if let Value::String(s) = v {
                                Some(s.clone())
                            } else {
                                None
                            }
                        })
                        .unwrap_or_default(),
                    redirected: resp_map
                        .get("redirected")
                        .and_then(|v| {
                            if let Value::Bool(b) = v {
                                Some(*b)
                            } else {
                                None
                            }
                        })
                        .unwrap_or(false),
                    cookies: resp_map
                        .get("cookies")
                        .and_then(|v| {
                            if let Value::Map(m) = v {
                                Some(
                                    m.iter()
                                        .filter_map(|(k, v)| {
                                            if let Value::String(s) = v {
                                                Some((k.clone(), s.clone()))
                                            } else {
                                                None
                                            }
                                        })
                                        .collect(),
                                )
                            } else {
                                None
                            }
                        })
                        .unwrap_or_default(),
                };

                let mut registry = CACHE_REGISTRY.lock().unwrap();
                if let Some(cache) = registry.get_mut(&cache_id) {
                    cache.set(key, cached, None);
                }
            }
        }
    }

    Ok(result)
}

fn cache_delete(cache_id: u64, url: &str) {
    let mut registry = CACHE_REGISTRY.lock().unwrap();
    if let Some(cache) = registry.get_mut(&cache_id) {
        cache.delete(url);
    }
}

fn cache_clear(cache_id: u64) {
    let mut registry = CACHE_REGISTRY.lock().unwrap();
    if let Some(cache) = registry.get_mut(&cache_id) {
        cache.clear();
    }
}

/// Convert reqwest Response to Intent Value
fn response_to_value(
    status: u16,
    headers: &reqwest::header::HeaderMap,
    body: String,
    final_url: &str,
    original_url: &str,
) -> Value {
    let mut response_map = HashMap::new();

    // Status code
    response_map.insert("status".to_string(), Value::Int(status as i64));

    // Status text
    let status_text = match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Unknown",
    };
    response_map.insert(
        "status_text".to_string(),
        Value::String(status_text.to_string()),
    );

    // Headers as a map
    let mut headers_map = HashMap::new();
    for (name, value) in headers.iter() {
        if let Ok(v) = value.to_str() {
            headers_map.insert(name.to_string(), Value::String(v.to_string()));
        }
    }
    response_map.insert("headers".to_string(), Value::Map(headers_map));

    // Body
    response_map.insert("body".to_string(), Value::String(body.clone()));

    // ok flag
    response_map.insert("ok".to_string(), Value::Bool((200..300).contains(&status)));

    // Final URL after redirects
    response_map.insert("url".to_string(), Value::String(final_url.to_string()));

    // Whether the request was redirected
    response_map.insert(
        "redirected".to_string(),
        Value::Bool(final_url != original_url),
    );

    Value::Map(response_map)
}

/// Maximum response body size (50MB default, configurable via NTNT_MAX_RESPONSE_SIZE)
/// @since v0.3.14
pub(crate) fn max_response_size() -> usize {
    static MAX_SIZE: OnceLock<usize> = OnceLock::new();
    *MAX_SIZE.get_or_init(configured_response_size)
}

// Other clients must not freeze fetch's first-use setting before load_env.
pub(super) fn configured_response_size() -> usize {
    std::env::var("NTNT_MAX_RESPONSE_SIZE")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(50 * 1024 * 1024)
}

// Fixture roots are local to the invoking test thread; production trust is unchanged.
#[cfg(test)]
thread_local! {
    static HTTP_TEST_ROOTS: std::cell::RefCell<Vec<reqwest::Certificate>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn build_http_client_for_target(
    cookie_store: bool,
    direct_loopback_http: bool,
    target: Option<ValidatedHttpTarget>,
) -> Result<reqwest::blocking::Client> {
    client_builder_for_target(cookie_store, direct_loopback_http, target)
        .build()
        .map_err(|error| {
            IntentError::runtime_error(format!("Failed to create HTTP client: {error}"))
        })
}

fn client_builder_for_target(
    cookie_store: bool,
    direct_loopback_http: bool,
    target: Option<ValidatedHttpTarget>,
) -> reqwest::blocking::ClientBuilder {
    let mut builder = reqwest::blocking::Client::builder()
        .cookie_store(cookie_store)
        .redirect(reqwest::redirect::Policy::none());

    #[cfg(test)]
    {
        builder = HTTP_TEST_ROOTS.with(|roots| {
            roots.borrow().iter().fold(builder, |builder, root| {
                builder.add_root_certificate(root.clone())
            })
        });
    }

    if let Some(target) = target {
        // A configured proxy would resolve the hostname independently and reopen the
        // validation-to-connection gap, so protected requests always connect directly.
        builder = builder
            .no_proxy()
            .resolve_to_addrs(&target.host, &target.addresses);
    }

    if direct_loopback_http {
        // Plaintext development traffic must remain on loopback even when the process
        // has system proxy settings.
        builder = builder.no_proxy();
    }
    builder
}

// The validated URL is the one sent. Only the resolver can outlive the deadline;
// it never receives request headers or a form body.
pub(super) fn oauth_request(
    method: reqwest::Method,
    url: reqwest::Url,
    expires: Instant,
) -> std::result::Result<reqwest::blocking::RequestBuilder, &'static str> {
    let mut policy = get_ssrf_config().clone();
    let production = production_mode_now();
    let dev = policy.oauth_loopback_http && !production;
    let app_env = std::env::var("APP_ENV").ok();
    let direct = validate_secret_transport(
        url.as_str(),
        true,
        if dev { app_env.as_deref() } else { None },
    )
    .map_err(|_| "HTTPS required")?;
    // Generic fetch opt-outs must not turn off OAuth destination checks.
    policy.enabled = true;
    policy.allow_private = false;
    let endpoint = url.clone();
    let target = probe::resolve_before(expires, move || {
        validated_http_target_with(
            &policy,
            production,
            endpoint.as_str(),
            &resolve_with_system_dns,
        )?
        .ok_or_else(|| "Missing target".into())
    })
    .map_err(|_| "destination blocked or unresolved")?;
    if direct && !target.addresses.iter().all(|a| a.ip().is_loopback()) {
        return Err("development HTTP requires only loopback addresses");
    }
    let client = client_builder_for_target(false, direct, Some(target))
        .retry(reqwest::retry::never())
        .build()
        .map_err(|_| "could not initialize HTTP client")?;
    Ok(client.request(method, url))
}

fn check_http_cancellation() -> Result<()> {
    if crate::stdlib::concurrent::is_current_task_cancelled() {
        return Err(IntentError::runtime_error("Task cancelled".to_string()));
    }
    Ok(())
}

/// Simple HTTP GET request
fn http_get(url: &str) -> Result<Value> {
    let mut result = http_fetch(&HashMap::from([("url".into(), Value::String(url.into()))]))?;
    // The string form historically exposes Set-Cookie only through response headers.
    if let Value::EnumValue {
        enum_name,
        variant,
        values,
        ..
    } = &mut result
    {
        if enum_name == "Result" && variant == "Ok" {
            if let Some(Value::Map(response)) = values.first_mut() {
                response.remove("cookies");
            }
        }
    }
    Ok(result)
}

fn secret_or_string<'a>(value: &'a Value, field: &str) -> Result<&'a str> {
    match value {
        Value::String(value) => Ok(value),
        Value::Secret(secret) => Ok(secret.expose()),
        other => Err(IntentError::type_error(format!(
            "fetch() {field} must be a String or Secret, got {}",
            other.type_name()
        ))),
    }
}

fn form_scalar(value: &Value) -> Result<String> {
    match value {
        Value::String(value) => Ok(value.clone()),
        Value::Secret(secret) => Ok(secret.expose().to_string()),
        Value::Int(value) => Ok(value.to_string()),
        Value::Float(value) => Ok(value.to_string()),
        Value::Bool(value) => Ok(value.to_string()),
        other => Err(IntentError::type_error(format!(
            "fetch() form values must be scalar or Secret, got {}",
            other.type_name()
        ))),
    }
}

fn is_loopback_url(url: &reqwest::Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(host);

    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

fn validate_secret_transport(
    url: &str,
    contains_secret: bool,
    app_env: Option<&str>,
) -> Result<bool> {
    if !contains_secret {
        return Ok(false);
    }

    let parsed = reqwest::Url::parse(url).map_err(|_| {
        IntentError::type_error("Secret-bearing HTTP requests require a valid URL".to_string())
    })?;

    if parsed.scheme() == "https" {
        return Ok(false);
    }

    let development = app_env.is_some_and(|value| value.eq_ignore_ascii_case("development"));
    if development && parsed.scheme() == "http" && is_loopback_url(&parsed) {
        return Ok(true);
    }

    Err(IntentError::type_error(
        "Secret-bearing HTTP requests require HTTPS; APP_ENV=development permits HTTP only for localhost or loopback IPs"
            .to_string(),
    ))
}

fn format_ssrf_error(reason: &str, direct_loopback_http: bool) -> String {
    let reason = if reason.starts_with("Host '") {
        "Host is blocked"
    } else if reason.starts_with("Could not resolve hostname:") {
        "Could not resolve hostname"
    } else if reason.starts_with("Blocked URL scheme:") {
        "Blocked URL scheme"
    } else {
        reason
    };
    if direct_loopback_http {
        format!(
            "SSRF protection: {reason}. APP_ENV=development permits plaintext loopback transport, but NTNT's SSRF policy remains independent"
        )
    } else {
        format!("SSRF protection: {reason}")
    }
}

struct PreparedHttpRequest {
    request: reqwest::blocking::RequestBuilder,
}

/// A sized request must neither send appended bytes nor silently end early.
struct FileBody<R>(std::io::Take<R>);

impl<R: Read> Read for FileBody<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let n = loop {
            if crate::stdlib::concurrent::is_current_task_cancelled() {
                return Err(std::io::Error::other("Task cancelled"));
            }
            match self.0.read(buffer) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                result => break result?,
            }
        };
        if n == 0 && self.0.limit() != 0 && !buffer.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "body_file was truncated",
            ));
        }
        Ok(n)
    }
}

fn body_file_path(opts: &HashMap<String, Value>) -> Result<Option<&str>> {
    let Some(path) = opts.get("body_file") else {
        return Ok(None);
    };
    let Value::String(path) = path else {
        return Err(IntentError::type_error(
            "fetch() body_file must be a String path",
        ));
    };
    if ["body", "json", "form"]
        .iter()
        .any(|key| opts.contains_key(*key))
    {
        return Err(IntentError::type_error(
            "fetch() body_file conflicts with body, json or form",
        ));
    }
    if let Some(Value::Map(headers)) = opts.get("headers") {
        if headers.keys().any(|key| {
            key.eq_ignore_ascii_case("content-length")
                || key.eq_ignore_ascii_case("transfer-encoding")
        }) {
            return Err(IntentError::type_error(
                "fetch() body_file sets its own length. Omit Content-Length and Transfer-Encoding",
            ));
        }
    }
    Ok(Some(path))
}

fn prepare_http_request(
    opts: &HashMap<String, Value>,
    app_env: Option<&str>,
    cookie_store: bool,
) -> Result<std::result::Result<PreparedHttpRequest, String>> {
    if crate::stdlib::concurrent::is_current_task_cancelled() {
        return Err(IntentError::runtime_error("Task cancelled".to_string()));
    }

    let url = match opts.get("url") {
        Some(Value::String(url)) => url.clone(),
        _ => {
            return Err(IntentError::type_error(
                "fetch() requires 'url' option".to_string(),
            ))
        }
    };

    let body_file = body_file_path(opts)?;
    let contains_secret = opts.values().any(Value::contains_secret);
    let direct_loopback_http = validate_secret_transport(&url, contains_secret, app_env)?;
    let target = match validated_http_target(&url) {
        Ok(target) => target,
        Err(reason) => return Ok(Err(format_ssrf_error(&reason, direct_loopback_http))),
    };

    let method = match opts.get("method") {
        Some(Value::String(method)) => method.to_uppercase(),
        None => "GET".to_string(),
        Some(other) => {
            return Err(IntentError::type_error(format!(
                "fetch() method must be a String, got {}",
                other.type_name()
            )))
        }
    };
    let client = match build_http_client_for_target(cookie_store, direct_loopback_http, target) {
        Ok(client) => client,
        Err(error) => return Ok(Err(error.to_string())),
    };
    let mut request = match method.as_str() {
        "GET" => client.get(&url),
        "POST" => client.post(&url),
        "PUT" => client.put(&url),
        "DELETE" => client.delete(&url),
        "PATCH" => client.patch(&url),
        "HEAD" => client.head(&url),
        _ => {
            return Err(IntentError::runtime_error(
                "Unsupported HTTP method".to_string(),
            ))
        }
    };

    if let Some(Value::Map(headers)) = opts.get("headers") {
        for (key, value) in headers {
            request = request.header(key.as_str(), secret_or_string(value, "header value")?);
        }
    } else if let Some(other) = opts.get("headers") {
        return Err(IntentError::type_error(format!(
            "fetch() headers must be a Map, got {}",
            other.type_name()
        )));
    }

    if let Some(Value::Map(cookies)) = opts.get("cookies") {
        let cookie_values: Result<Vec<String>> = cookies
            .iter()
            .map(|(key, value)| {
                secret_or_string(value, "cookie value").map(|value| format!("{key}={value}"))
            })
            .collect();
        let cookie_values = cookie_values?;
        if !cookie_values.is_empty() {
            request = request.header(COOKIE, cookie_values.join("; "));
        }
    } else if let Some(other) = opts.get("cookies") {
        return Err(IntentError::type_error(format!(
            "fetch() cookies must be a Map, got {}",
            other.type_name()
        )));
    }

    if let Some(Value::Map(auth)) = opts.get("auth") {
        let username = match auth.get("user") {
            Some(value) => secret_or_string(value, "basic-auth user")?,
            None => "",
        };
        let password = match auth.get("pass") {
            Some(value) => secret_or_string(value, "basic-auth password")?,
            None => "",
        };
        if !username.is_empty() {
            let encoded = base64::engine::general_purpose::STANDARD
                .encode(format!("{username}:{password}").as_bytes());
            request = request.header(AUTHORIZATION, format!("Basic {encoded}"));
        }
    } else if let Some(other) = opts.get("auth") {
        return Err(IntentError::type_error(format!(
            "fetch() auth must be a Map, got {}",
            other.type_name()
        )));
    }

    if let Some(body) = opts.get("body") {
        request = request.body(secret_or_string(body, "body")?.to_string());
    }
    if let Some(data) = opts.get("json") {
        let json_body = intent_value_to_json_expose(data)?;
        request = request
            .header("Content-Type", "application/json")
            .body(json_body.to_string());
    }
    if let Some(Value::Map(form_data)) = opts.get("form") {
        let form: Result<Vec<(String, String)>> = form_data
            .iter()
            .map(|(key, value)| form_scalar(value).map(|value| (key.clone(), value)))
            .collect();
        request = request.form(&form?);
    } else if let Some(other) = opts.get("form") {
        return Err(IntentError::type_error(format!(
            "fetch() form must be a Map, got {}",
            other.type_name()
        )));
    }

    match opts.get("timeout") {
        Some(Value::Int(timeout)) if *timeout >= 0 => {
            request = request.timeout(Duration::from_secs(*timeout as u64));
        }
        Some(Value::Int(_)) => {
            return Err(IntentError::type_error(
                "fetch() timeout must be non-negative".to_string(),
            ))
        }
        Some(other) => {
            return Err(IntentError::type_error(format!(
                "fetch() timeout must be an Int, got {}",
                other.type_name()
            )))
        }
        None => {}
    }

    if let Some(path) = body_file {
        let (file, length) = match super::fs::open_sized(path) {
            Ok(file) => file,
            Err(error) => return Ok(Err(format!("Failed to open body_file: {error}"))),
        };
        let body = FileBody(file.take(length));
        request = request.body(reqwest::blocking::Body::sized(body, length));
    }
    Ok(Ok(PreparedHttpRequest { request }))
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
enum RedirectMode {
    Follow,
    Manual,
    Error,
}

#[derive(Clone, Copy)]
struct RedirectPolicy {
    mode: RedirectMode,
    limit: usize,
    deadline: Option<Instant>,
}

fn chain_now() -> Instant {
    #[cfg(test)]
    if let Ok(now) = tests::CLOCK.try_with(tests::ChainClock::now) {
        return now;
    }
    Instant::now()
}

impl RedirectPolicy {
    fn parse(opts: &HashMap<String, Value>) -> Result<Self> {
        let explicit = match opts.get("redirect") {
            None => None,
            Some(Value::String(mode)) => Some(match mode.as_str() {
                "follow" => RedirectMode::Follow,
                "manual" => RedirectMode::Manual,
                "error" => RedirectMode::Error,
                _ => {
                    return Err(IntentError::type_error(
                        "fetch() redirect must be follow, manual, or error",
                    ))
                }
            }),
            _ => return Err(IntentError::type_error("fetch() redirect must be a String")),
        };
        let alias = match opts.get("follow_redirects") {
            None => None,
            Some(Value::Bool(true)) => Some(RedirectMode::Follow),
            Some(Value::Bool(false)) => Some(RedirectMode::Manual),
            _ => {
                return Err(IntentError::type_error(
                    "fetch() follow_redirects must be a Bool",
                ))
            }
        };
        if explicit.zip(alias).is_some_and(|(a, b)| a != b) {
            return Err(IntentError::type_error(
                "fetch() redirect conflicts with follow_redirects",
            ));
        }
        let mode = explicit.or(alias).unwrap_or(RedirectMode::Follow);
        let limit = match opts.get("max_redirects") {
            None => 5,
            Some(Value::Int(n)) if (1..=10).contains(n) => *n as usize,
            _ => {
                return Err(IntentError::type_error(
                    "fetch() max_redirects must be an Int in 1..10".to_string(),
                ))
            }
        };
        let deadline = if mode != RedirectMode::Manual {
            if let Some(Value::Map(headers)) = opts.get("headers") {
                if headers.keys().any(|key| key.eq_ignore_ascii_case("host")) {
                    return Err(IntentError::type_error(
                        "Explicit Host is forbidden with follow/error redirects".to_string(),
                    ));
                }
            }
            let seconds = match opts.get("timeout") {
                None => 30,
                Some(Value::Int(n)) if *n >= 0 => *n as u64,
                _ => {
                    return Err(IntentError::type_error(
                        "fetch() timeout must be a non-negative Int".to_string(),
                    ))
                }
            };
            Some(
                chain_now()
                    .checked_add(Duration::from_secs(seconds))
                    .ok_or_else(|| {
                        IntentError::type_error("fetch() timeout is too large".to_string())
                    })?,
            )
        } else {
            None
        };
        Ok(Self {
            mode,
            limit,
            deadline,
        })
    }

    fn bounded(self) -> bool {
        self.mode != RedirectMode::Manual
    }

    fn expired(self) -> Result<bool> {
        if crate::stdlib::concurrent::is_current_task_cancelled() {
            return Err(IntentError::runtime_error("Task cancelled".to_string()));
        }
        Ok(self
            .deadline
            .is_some_and(|deadline| chain_now() >= deadline))
    }
}

fn url_has_userinfo(url: &str) -> bool {
    url.strip_prefix("//")
        .or_else(|| url.split_once("://").map(|(_, authority)| authority))
        .is_some_and(|authority| {
            authority
                .split(['/', '?', '#'])
                .next()
                .is_some_and(|authority| authority.contains('@'))
        })
}

fn redirect_url(url: &str) -> std::result::Result<reqwest::Url, String> {
    if url.chars().any(char::is_control) {
        return Err("Invalid redirect URL".into());
    }
    if url_has_userinfo(url) {
        return Err("Redirect URL userinfo is forbidden".into());
    }
    let mut url = reqwest::Url::parse(url).map_err(|_| "Invalid redirect URL".to_string())?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("Redirect URL requires HTTP or HTTPS".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("Redirect URL userinfo is forbidden".into());
    }
    url.set_fragment(None);
    Ok(url)
}

fn denied_redirect(reason: impl std::fmt::Display) -> String {
    format!("{reason}; next request was not sent; an earlier request may have been processed")
}

fn redirect_options(
    opts: &mut HashMap<String, Value>,
    status: u16,
    origin_changed: bool,
) -> std::result::Result<(), String> {
    let method = match opts.get("method") {
        Some(Value::String(method)) => method.to_uppercase(),
        _ => "GET".to_string(),
    };
    let to_get = (status == 303 && method != "HEAD" && method != "GET")
        || (matches!(status, 301 | 302) && method == "POST");
    if to_get {
        opts.insert("method".into(), Value::String("GET".into()));
        for key in ["body", "json", "form", "body_file"] {
            opts.remove(key);
        }
        if let Some(Value::Map(headers)) = opts.get_mut("headers") {
            headers.retain(|key, _| {
                let key = key.to_ascii_lowercase();
                !key.starts_with("content-")
                    && !matches!(
                        key.as_str(),
                        "transfer-encoding" | "trailer" | "expect" | "digest"
                    )
            });
        }
    }
    if opts.contains_key("body_file") {
        return Err("Redirect would replay a body_file request body".into());
    }
    if origin_changed {
        if ["body", "json", "form"]
            .iter()
            .any(|key| opts.contains_key(*key))
        {
            return Err("Cross-origin redirect would replay a request body".into());
        }
        opts.remove("auth");
        opts.remove("cookies");
        if let Some(Value::Map(headers)) = opts.get_mut("headers") {
            headers.retain(|key, value| {
                !value.contains_secret()
                    && matches!(
                        key.to_ascii_lowercase().as_str(),
                        "accept" | "accept-language" | "user-agent"
                    )
            });
        }
    }
    Ok(())
}

struct HttpResponse {
    response: reqwest::blocking::Response,
    policy: RedirectPolicy,
    hops: usize,
}

/// Manual redirect transport shared by request-map consumers. Automatic following
/// remains disabled; each preparation resolves, validates and pins its own target.
fn send_http_request(
    opts: &HashMap<String, Value>,
    app_env: Option<&str>,
    cookie_store: bool,
) -> Result<std::result::Result<HttpResponse, String>> {
    let policy = RedirectPolicy::parse(opts)?;
    let mut effective = opts.clone();
    let mut visited = std::collections::HashSet::new();
    for hops in 0..=policy.limit {
        if policy.expired()? {
            return Ok(Err("HTTP chain timeout".into()));
        }
        if policy.bounded() {
            let Some(Value::String(url)) = effective.get("url") else {
                return Err(IntentError::type_error(
                    "fetch() requires 'url' option".to_string(),
                ));
            };
            let url = match redirect_url(url) {
                Ok(url) => url,
                Err(e) => return Ok(Err(if hops > 0 { denied_redirect(e) } else { e })),
            };
            let method = match effective.get("method") {
                Some(Value::String(method)) => method.to_uppercase(),
                _ => "GET".to_string(),
            };
            // POST-to-GET redirects may legitimately revisit the same URL.
            if !visited.insert((url.to_string(), method)) {
                return Ok(Err(denied_redirect("Redirect cycle detected")));
            }
            effective.insert("url".into(), Value::String(url.to_string()));
        }
        let prepared =
            match prepare_http_request(&effective, app_env, cookie_store && !policy.bounded())? {
                Ok(prepared) => prepared,
                Err(error) => {
                    return Ok(Err(if hops > 0 {
                        denied_redirect(error)
                    } else {
                        error
                    }))
                }
            };
        if policy.expired()? {
            return Ok(Err("HTTP chain timeout".into()));
        }
        let request = if let Some(deadline) = policy.deadline {
            prepared
                .request
                .timeout(deadline.saturating_duration_since(chain_now()))
        } else {
            prepared.request
        };
        #[cfg(test)]
        let request = if tests::CLOCK
            .try_with(|clock| clock.record(&request))
            .is_ok()
        {
            request.timeout(crate::system_fixture::HANG_GUARD)
        } else {
            request
        };
        let response = match request.send() {
            Ok(response) => response,
            Err(error) => {
                if effective.contains_key("body_file") {
                    check_http_cancellation()?;
                }
                return Ok(Err(format!(
                    "HTTP request failed: {}. A request may have been processed",
                    if error.is_builder() {
                        "Invalid HTTP request".to_string()
                    } else {
                        error.without_url().to_string()
                    }
                )));
            }
        };
        // The legacy consumer owns cancellation after receiving its response
        // (notably download's established "download cancelled" diagnostic).
        if policy.bounded() && policy.expired()? {
            return Ok(Err("HTTP chain timeout".into()));
        }
        if policy.mode == RedirectMode::Manual
            || !matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308)
        {
            return Ok(Ok(HttpResponse {
                response,
                policy,
                hops,
            }));
        }
        if policy.mode == RedirectMode::Error {
            return Ok(Err("HTTP redirect refused; next request was not sent; an earlier request may have been processed".into()));
        }
        let mut locations = response.headers().get_all(reqwest::header::LOCATION).iter();
        let Some(location) = locations.next() else {
            return Ok(Ok(HttpResponse {
                response,
                policy,
                hops,
            }));
        };
        if locations.next().is_some() || location.as_bytes().len() > 8192 {
            return Ok(Err(denied_redirect(
                "Invalid redirect Location count or size",
            )));
        }
        let location = match location.to_str() {
            Ok(location)
                if !location.trim().is_empty() && !location.chars().any(char::is_control) =>
            {
                location
            }
            _ => return Ok(Err(denied_redirect("Invalid redirect Location"))),
        };
        if url_has_userinfo(location) {
            return Ok(Err(denied_redirect("Redirect URL userinfo is forbidden")));
        }
        let next = response.url().join(location).ok();
        let Some(next) = next else {
            return Ok(Err(denied_redirect("Invalid redirect Location")));
        };
        let next = match redirect_url(next.as_str()) {
            Ok(next) => next,
            Err(e) => return Ok(Err(denied_redirect(e))),
        };
        if response.url().scheme() == "https" && next.scheme() == "http" {
            return Ok(Err(denied_redirect("HTTPS redirect downgrade forbidden")));
        }
        if hops == policy.limit {
            return Ok(Err(denied_redirect("Redirect limit exceeded")));
        }
        if let Err(error) = redirect_options(
            &mut effective,
            response.status().as_u16(),
            response.url().origin() != next.origin(),
        ) {
            return Ok(Err(denied_redirect(error)));
        }
        effective.insert("url".to_string(), Value::String(next.to_string()));
        // Drop the intermediate body without consuming it.
    }
    unreachable!()
}

/// Bound both received bytes and charset-decoded UTF-8 under the chain deadline.
fn read_redirect_body(
    mut response: reqwest::blocking::Response,
    policy: RedirectPolicy,
) -> Result<std::result::Result<String, String>> {
    let headers = response.headers().clone();
    let mut bytes = Vec::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        if policy.expired()? {
            return Ok(Err("HTTP chain timeout".into()));
        }
        let read = match response.read(&mut buffer) {
            Ok(n) => n,
            Err(_) => return Ok(Err("Failed to read response body".into())),
        };
        if read == 0 {
            break;
        }
        if read > max_response_size().saturating_sub(bytes.len()) {
            return Ok(Err("Response body too large".into()));
        }
        bytes.extend_from_slice(&buffer[..read]);
        #[cfg(test)]
        let _ = tests::ON_CHUNK.try_with(|observe| observe(bytes.len()));
    }
    decode_http_text(&bytes, &headers, policy, max_response_size())
}

fn decode_http_text(
    bytes: &[u8],
    headers: &reqwest::header::HeaderMap,
    policy: RedirectPolicy,
    limit: usize,
) -> Result<std::result::Result<String, String>> {
    let content_type = headers
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<mime::Mime>().ok());
    let charset = content_type
        .as_ref()
        .and_then(|mime| mime.get_param("charset"))
        .map(|value| value.as_str())
        .unwrap_or("utf-8");
    let encoding =
        encoding_rs::Encoding::for_label(charset.as_bytes()).unwrap_or(encoding_rs::UTF_8);
    let mut decoder = encoding.new_decoder();
    let mut body = String::new();
    let mut offset = 0usize;
    let mut output = [0; 4096];
    loop {
        if policy.expired()? {
            return Ok(Err("HTTP chain timeout".into()));
        }
        let end = bytes.len().min(offset.saturating_add(1024));
        let last = end == bytes.len();
        let (result, read, written, _) =
            decoder.decode_to_utf8(&bytes[offset..end], &mut output, last);
        if written > limit.saturating_sub(body.len()) {
            return Ok(Err("Decoded response body too large".into()));
        }
        // encoding_rs always emits complete, valid UTF-8 sequences.
        body.push_str(std::str::from_utf8(&output[..written]).expect("decoder UTF-8"));
        offset += read;
        if last && result == encoding_rs::CoderResult::InputEmpty {
            break;
        }
    }
    if policy.expired()? {
        return Ok(Err("HTTP chain timeout".into()));
    }
    Ok(Ok(body))
}

/// Full HTTP request with all options
fn http_fetch(opts: &HashMap<String, Value>) -> Result<Value> {
    let app_env = std::env::var("APP_ENV").ok();
    http_fetch_with_app_env(opts, app_env.as_deref())
}

pub(crate) fn http_fetch_with_app_env(
    opts: &HashMap<String, Value>,
    app_env: Option<&str>,
) -> Result<Value> {
    let url = match opts.get("url") {
        Some(Value::String(url)) => url.clone(),
        _ => {
            return Err(IntentError::type_error(
                "fetch() requires 'url' option".to_string(),
            ))
        }
    };
    let response = send_http_request(opts, app_env, true)?;
    match response {
        Ok(chain) => {
            check_http_cancellation()?;
            let response = chain.response;
            let status = response.status().as_u16();
            let headers = response.headers().clone();
            let final_url = response.url().to_string();

            // Extract cookies from response
            let mut response_cookies = HashMap::new();
            for cookie_header in headers.get_all(SET_COOKIE) {
                if let Ok(cookie_str) = cookie_header.to_str() {
                    if let Some(equals_pos) = cookie_str.find('=') {
                        let name = cookie_str[..equals_pos].to_string();
                        let rest = &cookie_str[equals_pos + 1..];
                        let value = rest.split(';').next().unwrap_or("").to_string();
                        response_cookies.insert(name, Value::String(value));
                    }
                }
            }

            let body = if chain.policy.bounded() {
                read_redirect_body(response, chain.policy)?
            } else {
                response.text().map_err(|e| e.without_url().to_string())
            };
            check_http_cancellation()?;
            match body {
                Ok(body) => {
                    let mut resp_value =
                        response_to_value(status, &headers, body, &final_url, &url);
                    if let Value::Map(ref mut map) = resp_value {
                        map.insert("redirected".into(), Value::Bool(chain.hops > 0));
                    }
                    // Add cookies to response
                    if let Value::Map(ref mut map) = resp_value {
                        if !response_cookies.is_empty() {
                            map.insert("cookies".to_string(), Value::Map(response_cookies));
                        }
                    }
                    Ok(Value::ok(resp_value))
                }
                Err(e) => Ok(Value::err(Value::String(format!(
                    "Failed to read response body: {}",
                    e
                )))),
            }
        }
        Err(e) => Ok(Value::err(Value::String(e))),
    }
}

#[derive(Clone, Copy)]
struct DownloadOptions {
    overwrite: bool,
    create_parent: bool,
}

fn download_temp_path(path: &Path) -> Result<PathBuf> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty());
    let directory = parent.unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| IntentError::type_error("download() path must name a file".to_string()))?;
    Ok(directory.join(format!(
        ".{file_name}.ntnt-download-{}",
        uuid::Uuid::new_v4()
    )))
}

fn response_headers_value(headers: &reqwest::header::HeaderMap) -> Value {
    Value::Map(
        headers
            .iter()
            .filter_map(|(name, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|value| (name.to_string(), Value::String(value.to_string())))
            })
            .collect(),
    )
}

fn promote_download(
    temporary_path: &Path,
    destination: &Path,
    overwrite: bool,
) -> std::io::Result<()> {
    if !overwrite {
        std::fs::hard_link(temporary_path, destination)?;
        return std::fs::remove_file(temporary_path);
    }

    prepare_overwrite_permissions(temporary_path, destination)?;
    replace_download(temporary_path, destination)
}

fn prepare_overwrite_permissions(temporary_path: &Path, destination: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    match std::fs::symlink_metadata(destination) {
        Ok(metadata) if metadata.file_type().is_file() => {
            std::fs::set_permissions(temporary_path, metadata.permissions())?;
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    #[cfg(not(unix))]
    let _ = (temporary_path, destination);
    Ok(())
}

fn replace_download(temporary_path: &Path, destination: &Path) -> std::io::Result<()> {
    #[cfg(not(windows))]
    {
        std::fs::rename(temporary_path, destination)
    }

    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
        };

        let source = temporary_path
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>();
        let destination = destination
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>();
        let result = unsafe {
            MoveFileExW(
                source.as_ptr(),
                destination.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if result == 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

fn commit_redirect_download(
    policy: RedirectPolicy,
    temporary_path: &Path,
    destination: &Path,
    overwrite: bool,
    cleanup: impl FnOnce(&Path) -> std::io::Result<()>,
) -> Result<std::result::Result<Option<String>, String>> {
    if policy.expired()? {
        return Ok(Err("HTTP chain timeout".into()));
    }
    if overwrite {
        if let Err(error) = prepare_overwrite_permissions(temporary_path, destination) {
            return Ok(Err(format!(
                "Failed to prepare download permissions: {error}"
            )));
        }
        // Permission preparation can block too. Recheck immediately before the
        // replacing filesystem operation, not merely before its preparation.
        if policy.expired()? {
            return Ok(Err("HTTP chain timeout".into()));
        }
        return Ok(replace_download(temporary_path, destination)
            .map(|_| None)
            .map_err(|e| format!("Failed to promote download: {e}")));
    }
    if let Err(error) = std::fs::hard_link(temporary_path, destination) {
        return Ok(Err(format!("Failed to promote download: {error}")));
    }
    // A successful link is the commit point. Cleanup cannot undo success.
    Ok(Ok(cleanup(temporary_path).err().map(|error| {
        format!("Download committed; temporary cleanup failed: {error}")
    })))
}

fn http_download(
    request_options: &HashMap<String, Value>,
    file_path: &str,
    file_options: DownloadOptions,
) -> Result<Value> {
    if request_options.contains_key("body_file") {
        return Err(IntentError::type_error(
            "body_file is only supported by fetch()",
        ));
    }
    let path = Path::new(file_path);
    if path.exists() && !file_options.overwrite {
        return Ok(Value::err(Value::String(format!(
            "download() destination already exists: {file_path}"
        ))));
    }

    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        if !parent.exists() {
            if !file_options.create_parent {
                return Ok(Value::err(Value::String(format!(
                    "download() parent directory does not exist: {}",
                    parent.display()
                ))));
            }
            std::fs::create_dir_all(parent).map_err(|error| {
                IntentError::runtime_error(format!("Failed to create directory: {error}"))
            })?;
        }
    }

    let app_env = std::env::var("APP_ENV").ok();
    let chain = match send_http_request(request_options, app_env.as_deref(), false)? {
        Ok(chain) => chain,
        Err(error) => return Ok(Value::err(Value::String(error))),
    };
    save_download(chain, file_path, file_options)
}

fn save_download(
    chain: HttpResponse,
    file_path: &str,
    file_options: DownloadOptions,
) -> Result<Value> {
    let path = Path::new(file_path);
    let policy = chain.policy;
    let mut response = chain.response;
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    if !(200..300).contains(&status) {
        return Ok(Value::err(Value::String(format!(
            "HTTP error: status {status}"
        ))));
    }

    let temporary_path = download_temp_path(path)?;
    let mut temporary = match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary_path)
    {
        Ok(file) => file,
        Err(error) => {
            return Ok(Value::err(Value::String(format!(
                "Failed to create temporary download: {error}"
            ))))
        }
    };

    let mut hash = Sha256::new();
    let transfer = (|| -> Result<std::result::Result<i64, String>> {
        let mut buffer = [0_u8; 64 * 1024];
        let mut bytes_written = 0_i64;
        loop {
            if crate::stdlib::concurrent::is_current_task_cancelled() {
                return Err(IntentError::runtime_error("download cancelled".to_string()));
            }
            if policy.expired()? {
                return Ok(Err("HTTP chain timeout".into()));
            }
            let read = match response.read(&mut buffer) {
                Ok(read) => read,
                Err(_) => return Ok(Err("Failed to read response".into())),
            };
            if read == 0 {
                break;
            }
            if policy.bounded() && read > max_response_size().saturating_sub(bytes_written as usize)
            {
                return Ok(Err("Response body too large".into()));
            }
            if let Err(error) = temporary.write_all(&buffer[..read]) {
                return Ok(Err(format!("Failed to write file: {error}")));
            }
            hash.update(&buffer[..read]);
            bytes_written += read as i64;
            #[cfg(test)]
            let _ = tests::ON_CHUNK.try_with(|observe| observe(bytes_written as usize));
        }
        if policy.bounded() && policy.expired()? {
            return Ok(Err("HTTP chain timeout".into()));
        }
        if let Err(error) = temporary.flush().and_then(|_| temporary.sync_all()) {
            return Ok(Err(format!("Failed to flush file: {error}")));
        }
        if policy.bounded() && policy.expired()? {
            return Ok(Err("HTTP chain timeout".into()));
        }
        Ok(Ok(bytes_written))
    })();
    drop(temporary);
    let bytes_written = match transfer {
        Ok(Ok(bytes)) => bytes,
        other => {
            let _ = std::fs::remove_file(&temporary_path);
            return match other {
                Err(error) => Err(error),
                Ok(Err(error)) => Ok(Value::err(Value::String(error))),
                _ => unreachable!(),
            };
        }
    };
    let promotion = if policy.bounded() {
        commit_redirect_download(
            policy,
            &temporary_path,
            path,
            file_options.overwrite,
            |path| std::fs::remove_file(path),
        )
    } else {
        Ok(
            promote_download(&temporary_path, path, file_options.overwrite)
                .map(|_| None)
                .map_err(|e| format!("Failed to promote download: {e}")),
        )
    };
    let cleanup_warning = match promotion {
        Ok(Ok(warning)) => warning,
        other => {
            let _ = std::fs::remove_file(&temporary_path);
            return match other {
                Err(error) => Err(error),
                Ok(Err(error)) => Ok(Value::err(Value::String(error))),
                _ => unreachable!(),
            };
        }
    };

    let mut info = HashMap::from([
        ("status".to_string(), Value::Int(status as i64)),
        ("path".to_string(), Value::String(file_path.to_string())),
        ("size".to_string(), Value::Int(bytes_written)),
        ("bytes_written".to_string(), Value::Int(bytes_written)),
        ("sha256".into(), Value::String(hex::encode(hash.finalize()))),
        ("headers".to_string(), response_headers_value(&headers)),
    ]);
    if let Some(warning) = cleanup_warning {
        info.insert("cleanup_warning".into(), Value::String(warning));
        info.insert(
            "temporary_path".into(),
            Value::String(temporary_path.display().to_string()),
        );
    }
    Ok(Value::ok(Value::Map(info)))
}

fn download_file_options(
    value: Option<&Value>,
    defaults: DownloadOptions,
) -> Result<DownloadOptions> {
    let Some(value) = value else {
        return Ok(defaults);
    };
    let Value::Map(options) = value else {
        return Err(IntentError::type_error(
            "download() file options must be a Map".to_string(),
        ));
    };
    let boolean = |name: &str, fallback: bool| match options.get(name) {
        Some(Value::Bool(value)) => Ok(*value),
        Some(other) => Err(IntentError::type_error(format!(
            "download() {name} must be a Bool, got {}",
            other.type_name()
        ))),
        None => Ok(fallback),
    };
    Ok(DownloadOptions {
        overwrite: boolean("overwrite", defaults.overwrite)?,
        create_parent: boolean("create_parent", defaults.create_parent)?,
    })
}

fn download_from_args(args: &[Value]) -> Result<Value> {
    let Value::String(file_path) = &args[1] else {
        return Err(IntentError::type_error(
            "download() file path must be a String".to_string(),
        ));
    };
    let (request_options, defaults) = match &args[0] {
        Value::String(url) => (
            HashMap::from([("url".to_string(), Value::String(url.clone()))]),
            DownloadOptions {
                overwrite: true,
                create_parent: true,
            },
        ),
        Value::Map(options) => (
            options.clone(),
            DownloadOptions {
                overwrite: false,
                create_parent: false,
            },
        ),
        other => {
            return Err(IntentError::type_error(format!(
                "download() requires a URL String or request Map, got {}",
                other.type_name()
            )))
        }
    };
    let file_options = download_file_options(args.get(2), defaults)?;
    http_download(&request_options, file_path, file_options)
}

/// Initialize the std/http module
pub fn init() -> HashMap<String, Value> {
    let mut module: HashMap<String, Value> = HashMap::new();

    // @ntnt probe_fetch
    // @module std/http
    // @signature probe_fetch(options: Map) -> Result<Map, String>
    // Perform a fresh direct HTTP/1.1 GET monitoring sample; never follow redirects,
    // use proxies/pools, retry addresses, or replay HTTP. Select only the first address
    // from the existing SSRF-approved DNS set (a failed first address is terminal).
    // Options: url, timeout_ms (default 30000; Int 1..60000), optional start_deadline_ms
    // (UTC epoch ms) and start_monotonic_deadline_ms (std/time monotonic_now origin).
    // Start authorization is checked after DNS/socket setup immediately before TCP
    // connect, the first target contact (SYN), not the later HTTP write. Expiry returns
    // exactly start_deadline_expired. This is userspace check-adjacent-syscall timing,
    // not a guarantee about NIC wire time. Once contact is authorized, TLS and response
    // may complete after the start deadline, subject to the independent timeout budget.
    // sample_started_at_ms records the first connect attempt, sample_finished_at_ms
    // the completed response; these UTC timestamps are not admission/queue timestamps.
    // TLS verifies against host CA roots and the hostname, without bundled roots.
    // SSL_CERT_FILE / SSL_CERT_DIR override host discovery. Trust is cached at first
    // TLS use; restart NTNT after updates. Initial local OS/filesystem trust discovery
    // is synchronous and cannot be interrupted by the network timeout budget.
    // Existing HTTP SSRF policy applies;
    // disabling SSRF protection rejects this probe API rather than bypassing validation.
    // GET is the only method; redirect:manual/follow_redirects:false are optional.
    // All other fetch options, credentials, headers, and Secret values are rejected.
    // Timeout includes DNS, setup, connect, TLS and response. At most 16 complete probes
    // run concurrently. Blocking system DNS can outlive caller waiting, but its worker
    // cannot connect; at most 16 DNS workers run simultaneously, including timed-out
    // workers. Probe or resolver saturation returns an error without target contact.
    // Body bytes and decoded UTF-8 are capped by NTNT_MAX_RESPONSE_SIZE (default 50 MiB).
    // @param options Probe options Map
    // @returns Result<Map, String> with status, body, headers and sample timestamps
    // @see_also fetch
    // @tags #network
    module.insert(
        "probe_fetch".into(),
        Value::NativeFunction {
            name: "probe_fetch".into(),
            arity: 1,
            max_arity: 1,
            requires: None,
            func: |args| {
                let result = match args.first() {
                    Some(Value::Map(opts)) => probe::fetch(opts),
                    _ => Err("probe_fetch requires an options Map".into()),
                };
                Ok(match result {
                    Ok(value) => Value::ok(value),
                    Err(error) => Value::err(Value::String(error)),
                })
            },
        },
    );

    // @ntnt fetch
    // @module std/http
    // @module_description HTTP client for making requests to external services
    // @signature fetch(url_or_options: String | Map, options?: Map) -> Result<Response, String>
    // Make an HTTP request to a URL.
    //
    // Accepts one or two arguments:
    // - One argument: a URL string for a simple GET request, or an options map
    //   with full control over method, headers, body, authentication, cookies, and timeout.
    // - Two arguments: a URL string and an options map. The URL is merged into
    //   the options map automatically.
    // Options map keys: url, method, headers, body, body_file, json, form, auth, cookies, timeout,
    // redirect, follow_redirects, max_redirects. Redirect defaults to "follow".
    // "manual" returns the actual response; "error" rejects 301/302/303/307/308 even
    // without Location. follow_redirects:true/false aliases follow/manual; conflicting
    // options fail before contact or cache lookup. max_redirects defaults to 5 (1..10).
    // Follow validates and pins every protected hop without proxies. Follow/error reject
    // URL userinfo, controls, and explicit Host. Follow also rejects HTTPS downgrades,
    // cycles, and malformed/multiple/oversized Location; missing Location is terminal.
    // Origins compare scheme, normalized hostname and effective port. Same-origin
    // credentials (including Secret values) survive. Origin changes permanently strip
    // auth/cookies and caller headers except non-Secret Accept, Accept-Language, User-Agent.
    // Response cookies are never forwarded. Cross-origin body replay fails before contact.
    // POST 301/302 and non-GET/HEAD 303 become GET, clearing bodies and entity headers.
    // body_file takes a regular file path and streams its bytes with Content-Length.
    // Relative paths resolve from the calling script. Keep the file unchanged until
    // fetch returns. Omit body, json, form, Content-Length and Transfer-Encoding.
    // A redirect that would resend the file fails even on the same origin.
    // Follow/error use one timeout budget (default 30 seconds); zero expires before contact.
    // Blocking system DNS and filesystem operations cannot be interrupted by this budget.
    // Text honors Content-Type charset and BOM, replacing malformed sequences. Received
    // bytes and decoded UTF-8 are each capped by NTNT_MAX_RESPONSE_SIZE (default 50 MiB).
    // Explicit manual preserves legacy timeout/size behavior. HTTP 4xx/5xx remain Ok responses.
    // Cycle identity includes normalized URL and method, allowing same-URL POST-to-GET redirects.
    // Secret values are accepted in headers, cookies, basic-auth fields, raw bodies,
    // JSON leaves, and form values. Every remaining Secret requires HTTPS on each hop;
    // APP_ENV=development permits same-origin loopback HTTP redirects through the existing
    // independent SSRF gate and direct connection. Removed values never return on A->B->A.
    // A denied next request does not undo an earlier request that may have been processed.
    // @param url_or_options A URL string for GET, or a Map with request options
    // @param options (optional) A Map with request options when first argument is a URL string
    // @returns Result<Response, String> where Response is a Map with status, status_text, headers, body, ok, url, redirected, and cookies fields
    // @see_also download, cache_fetch
    // @since v0.1.0
    // @tags #network
    // @example fetch("https://api.example.com/data") => Ok({status: 200, body: "...", ...}) ~ "Simple GET request"
    // @example fetch("https://example.com/object", map { "method": "PUT", "body_file": "whole.bin" }) ~ "Stream a binary file with its length"
    // @example ~ "POST with JSON body (1-arg form)"
    //   let opts = map {
    //     "url": "https://api.example.com",
    //     "method": "POST",
    //     "json": map { "key": "value" }
    //   }
    //   fetch(opts)
    // @expected Ok({status: 201, ...})
    // @example ~ "POST with JSON body (2-arg form)"
    //   fetch("https://api.example.com", map {
    //     "method": "POST",
    //     "json": map { "key": "value" }
    //   })
    // @expected Ok({status: 201, ...})
    // @error TypeError ~ "fetch() requires a URL string or options map" fix: "Pass a String URL or a Map with request options"
    // @error TypeError ~ "fetch() requires 'url' option" fix: "Include 'url' key in the options map"
    // @error TypeError ~ "fetch() follow_redirects must be a Bool" fix: "Pass true or false for follow_redirects"
    // @error TypeError ~ "fetch() redirect conflicts with follow_redirects" fix: "Use one redirect option or matching aliases"
    // @error TypeError ~ "Secret-bearing HTTP requests require HTTPS" fix: "Use HTTPS, or set APP_ENV=development for localhost/loopback HTTP"
    // @error RuntimeError ~ "Unsupported HTTP method" fix: "Use GET, POST, PUT, DELETE, PATCH, or HEAD"
    module.insert(
        "fetch".to_string(),
        Value::NativeFunction {
            name: "fetch".to_string(),
            arity: 1,
            max_arity: 2,
            requires: None,
            func: |args| {
                if args.len() == 2 {
                    // Two-arg form: fetch(url, options)
                    match (&args[0], &args[1]) {
                        (Value::String(url), Value::Map(opts)) => {
                            let mut merged = opts.clone();
                            merged.insert("url".to_string(), Value::String(url.clone()));
                            http_fetch(&merged)
                        }
                        _ => Err(IntentError::type_error(
                            "fetch(url, options) requires a String URL and an options Map"
                                .to_string(),
                        )),
                    }
                } else {
                    // One-arg form: fetch(url) or fetch(options)
                    match &args[0] {
                        Value::String(url) => http_get(url),
                        Value::Map(opts) => http_fetch(opts),
                        _ => Err(IntentError::type_error(
                            "fetch() requires a URL string or options map".to_string(),
                        )),
                    }
                }
            },
        },
    );

    // @ntnt download
    // @module std/http
    // @signature download(url_or_options: String | Map, file_path: String, file_options?: Map) -> Result<Map, String>
    // Stream an HTTP response to a file and promote it atomically.
    //
    // A String performs the legacy GET behavior, including parent creation, overwrite,
    // and preservation of Unix regular-file permissions when replacing a destination.
    // A request Map accepts the same request fields and safety rules as fetch() except body_file. Its safe
    // file defaults reject overwrite and missing parents. file_options can set overwrite
    // and create_parent. Failed requests leave an existing destination unchanged.
    // Both forms follow redirects by default with the same modes as fetch(). Follow/error
    // streamed bytes are bounded by NTNT_MAX_RESPONSE_SIZE. HTTP status errors never echo
    // response bodies. Explicit manual retains legacy transfer budgets and cancellation. Failures before promotion preserve
    // the destination and remove the temporary file. Promotion is the commit point;
    // committed no-overwrite cleanup failure returns Ok with cleanup_warning and temporary_path.
    // sha256 is the lowercase hex SHA-256 of the bytes written, computed during transfer.
    // @param url_or_options A URL String for GET or a fetch-compatible request Map
    // @param file_path The local file path to save the downloaded content
    // @param file_options Optional Map with overwrite and create_parent Bool fields
    // @returns Result<Map{status: Int, path: String, size: Int, bytes_written: Int, sha256: String, headers: Map}, String>
    // @see_also fetch
    // @since v0.1.0
    // @tags #network
    // @example download("https://example.com/file.zip", "./file.zip") => Ok({status: 200, path: "./file.zip", size: 1024, bytes_written: 1024, sha256: "...", ...}) ~ "Legacy GET download"
    // @example download(map { "url": "https://example.com/audio", "method": "POST", "json": map { "text": "Hello" } }, "./take.wav", map { "create_parent": true }) => Ok({status: 200, path: "./take.wav", ...}) ~ "Binary POST download"
    // @error TypeError ~ "download() requires a URL String or request Map" fix: "Pass a URL String or fetch-compatible request Map"
    // @error RuntimeError ~ "Failed to create directory: ..." fix: "Ensure the parent directory path is valid and writable"
    // @error RuntimeError ~ "Failed to create file: ..." fix: "Ensure the file path is valid and writable"
    // @error RuntimeError ~ "HTTP error: status ..." fix: "Check the URL and server availability"
    module.insert(
        "download".to_string(),
        Value::NativeFunction {
            name: "download".to_string(),
            arity: 2,
            max_arity: 3,
            requires: None,
            func: download_from_args,
        },
    );

    // @ntnt Cache
    // @module std/http
    // @signature Cache(ttl_seconds: Int) -> Map
    // Create a response cache with a time-to-live (TTL) in seconds.
    //
    // Returns a cache object (Map) that can be used with cache_fetch, cache_delete,
    // and cache_clear to cache HTTP responses. Cached entries automatically expire
    // after the specified TTL. The cache object contains an internal _cache_id field.
    // @param ttl_seconds The default time-to-live for cached entries, in seconds
    // @returns Map containing a _cache_id field for use with cache helper functions
    // @see_also cache_fetch, cache_delete, cache_clear
    // @since v0.1.0
    // @tags #network
    // @example Cache(300) => {_cache_id: 1} ~ "Create a cache with 5-minute TTL"
    // @error TypeError ~ "Cache() requires TTL in seconds (integer)" fix: "Pass an Int value for the TTL"
    module.insert(
        "Cache".to_string(),
        Value::NativeFunction {
            name: "Cache".to_string(),
            arity: 1,
            max_arity: 1,
            requires: None,
            func: |args| match &args[0] {
                Value::Int(ttl) => {
                    let cache_id = get_next_cache_id();

                    // Create and register the cache
                    {
                        let mut registry = CACHE_REGISTRY.lock().unwrap();
                        registry.insert(cache_id, ResponseCache::new(*ttl as u64));
                    }

                    // Return a map with the cache_id that methods can use
                    let mut cache_obj: HashMap<String, Value> = HashMap::new();
                    cache_obj.insert("_cache_id".to_string(), Value::Int(cache_id as i64));

                    Ok(Value::Map(cache_obj))
                }
                _ => Err(IntentError::type_error(
                    "Cache() requires TTL in seconds (integer)".to_string(),
                )),
            },
        },
    );

    // @ntnt cache_fetch
    // @module std/http
    // @signature cache_fetch(cache_obj: Map, url_or_options: String | Map) -> Result<Response, String>
    // Fetch a URL using a cache, returning a cached response if available.
    //
    // Checks the cache for a response matching the URL and redirect policy/hop limit.
    // Redirect mode, aliases, hop limit and follow/error timeout are validated on cache hits.
    // Secret-bearing request options are rejected because cache keys do not include credentials.
    // Use fetch() directly for body_file uploads. Cache keys do not include file contents.
    // On a cache miss, performs the HTTP request via fetch(), stores the
    // successful response in the cache, and returns it. This is the internal
    // function backing cache.fetch() method calls.
    // @param cache_obj A cache object created by Cache()
    // @param url_or_options A URL string or options Map (must include 'url' key)
    // @returns Result<Response, String> with the HTTP response (from cache or network)
    // @see_also Cache, cache_delete, cache_clear, fetch
    // @since v0.1.0
    // @tags #network
    // @example cache_fetch(my_cache, "https://api.example.com/data") => Ok({status: 200, ...}) ~ "Fetch with caching"
    // @error TypeError ~ "Invalid cache object" fix: "Pass a cache object created by Cache()"
    // @error TypeError ~ "Expected cache object" fix: "First argument must be a Map with _cache_id"
    // @error TypeError ~ "Options must include 'url'" fix: "Include 'url' key in the options map"
    // @error TypeError ~ "cache.fetch() requires URL string or options map" fix: "Pass a String URL or a Map with request options"
    module.insert(
        "cache_fetch".to_string(),
        Value::NativeFunction {
            name: "cache_fetch".to_string(),
            arity: 2,
            max_arity: 2,
            requires: None,
            func: |args| {
                let cache_id = match &args[0] {
                    Value::Map(m) => match m.get("_cache_id") {
                        Some(Value::Int(id)) => *id as u64,
                        _ => {
                            return Err(IntentError::type_error("Invalid cache object".to_string()))
                        }
                    },
                    _ => return Err(IntentError::type_error("Expected cache object".to_string())),
                };

                match &args[1] {
                    Value::String(url) => cache_fetch(cache_id, url, None),
                    Value::Map(opts) => {
                        let url = match opts.get("url") {
                            Some(Value::String(u)) => u.clone(),
                            _ => {
                                return Err(IntentError::type_error(
                                    "Options must include 'url'".to_string(),
                                ))
                            }
                        };
                        cache_fetch(cache_id, &url, Some(opts))
                    }
                    _ => Err(IntentError::type_error(
                        "cache.fetch() requires URL string or options map".to_string(),
                    )),
                }
            },
        },
    );

    // @ntnt cache_delete
    // @module std/http
    // @signature cache_delete(cache_obj: Map, url: String) -> Unit
    // Remove a cached response for a specific URL.
    //
    // Evicts all redirect-policy variants for the given URL, if present.
    // This is the internal function backing cache.delete() method calls.
    // @param cache_obj A cache object created by Cache()
    // @param url The URL whose cached response should be removed
    // @returns Unit
    // @see_also Cache, cache_fetch, cache_clear
    // @since v0.1.0
    // @tags #network
    // @example cache_delete(my_cache, "https://api.example.com/data") => () ~ "Invalidate a cached URL"
    // @error TypeError ~ "Invalid cache object" fix: "Pass a cache object created by Cache()"
    // @error TypeError ~ "Expected cache object" fix: "First argument must be a Map with _cache_id"
    // @error TypeError ~ "cache.delete() requires URL string" fix: "Pass a String URL as the second argument"
    module.insert(
        "cache_delete".to_string(),
        Value::NativeFunction {
            name: "cache_delete".to_string(),
            arity: 2,
            max_arity: 2,
            requires: None,
            func: |args| {
                let cache_id = match &args[0] {
                    Value::Map(m) => match m.get("_cache_id") {
                        Some(Value::Int(id)) => *id as u64,
                        _ => {
                            return Err(IntentError::type_error("Invalid cache object".to_string()))
                        }
                    },
                    _ => return Err(IntentError::type_error("Expected cache object".to_string())),
                };

                if let Value::String(url) = &args[1] {
                    cache_delete(cache_id, url);
                    Ok(Value::Unit)
                } else {
                    Err(IntentError::type_error(
                        "cache.delete() requires URL string".to_string(),
                    ))
                }
            },
        },
    );

    // @ntnt cache_clear
    // @module std/http
    // @signature cache_clear(cache_obj: Map) -> Unit
    // Remove all cached responses from a cache.
    //
    // Evicts every entry from the specified cache object, regardless of TTL.
    // This is the internal function backing cache.clear() method calls.
    // @param cache_obj A cache object created by Cache()
    // @returns Unit
    // @see_also Cache, cache_fetch, cache_delete
    // @since v0.1.0
    // @tags #network
    // @example cache_clear(my_cache) => () ~ "Clear all cached responses"
    // @error TypeError ~ "Invalid cache object" fix: "Pass a cache object created by Cache()"
    // @error TypeError ~ "Expected cache object" fix: "First argument must be a Map with _cache_id"
    module.insert(
        "cache_clear".to_string(),
        Value::NativeFunction {
            name: "cache_clear".to_string(),
            arity: 1,
            max_arity: 1,
            requires: None,
            func: |args| {
                let cache_id = match &args[0] {
                    Value::Map(m) => match m.get("_cache_id") {
                        Some(Value::Int(id)) => *id as u64,
                        _ => {
                            return Err(IntentError::type_error("Invalid cache object".to_string()))
                        }
                    },
                    _ => return Err(IntentError::type_error("Expected cache object".to_string())),
                };

                cache_clear(cache_id);
                Ok(Value::Unit)
            },
        },
    );

    module
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_peer::{blocking_stream, read_fixture_request, serve_connections};
    use crate::system_fixture::HANG_GUARD;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{mpsc, Arc};
    use std::thread;
    use std::time::Duration;

    static DOWNLOAD_COUNTER: AtomicUsize = AtomicUsize::new(0);

    // Production configuration is process-global and cached in OnceLocks. Keep
    // environment-dependent cases isolated under both nextest and plain libtest.
    fn run_http_environment_case(name: &str) -> bool {
        let test = format!("stdlib::http::tests::{name}");
        const GUARD: &str = "NTNT_HTTP_ISOLATED_TEST";
        if std::env::var(GUARD).ok().as_deref() == Some(test.as_str()) {
            return false;
        }
        let mut output = tempfile::tempfile().expect("create isolated test log");
        let mut command =
            std::process::Command::new(std::env::current_exe().expect("current test executable"));
        command.args(["--exact", &test, "--nocapture", "--test-threads=1"]);
        for (key, _) in std::env::vars_os() {
            let text = key.to_string_lossy();
            if text.starts_with("NTNT_")
                || text == "APP_ENV"
                || text.to_ascii_lowercase().ends_with("_proxy")
            {
                command.env_remove(key);
            }
        }
        command
            .env(GUARD, &test)
            .env("NTNT_ENV", "development")
            .env("NTNT_SSRF_PROTECTION", "true")
            .env("NTNT_ALLOW_LOCALHOST", "true")
            .env("NTNT_ALLOW_PRIVATE_IPS", "false")
            .stdout(output.try_clone().expect("clone test stdout"))
            .stderr(output.try_clone().expect("clone test stderr"));
        let status = fixture_runtime().block_on(async {
            let mut child = tokio::process::Command::from(command)
                .kill_on_drop(true)
                .spawn()
                .expect("spawn isolated HTTP test");
            match tokio::time::timeout(HANG_GUARD, child.wait()).await {
                Ok(result) => result.expect("wait for isolated HTTP test"),
                Err(_) => {
                    child.kill().await.expect("reap hung HTTP test");
                    panic!("isolated HTTP test hung: {test}");
                }
            }
        });
        std::io::Seek::rewind(&mut output).expect("rewind test log");
        let mut log = String::new();
        output.read_to_string(&mut log).expect("read test log");
        assert!(status.success(), "isolated HTTP test failed: {test}\n{log}");
        assert!(
            log.contains(&test) && log.contains("test result: ok. 1 passed;"),
            "isolated HTTP test did not execute exactly one passing case: {test}\n{log}"
        );
        true
    }

    fn response_status(value: Value) -> i64 {
        let Value::EnumValue {
            enum_name,
            variant,
            values,
        } = value
        else {
            panic!("fetch returned a non-Result value");
        };
        assert_eq!(enum_name, "Result");
        assert_eq!(variant, "Ok", "HTTP result: {values:?}");
        let Value::Map(response) = &values[0] else {
            panic!("fetch returned a non-map response");
        };
        let Some(Value::Int(status)) = response.get("status") else {
            panic!("fetch response omitted integer status");
        };
        *status
    }

    fn result_map(value: Value) -> HashMap<String, Value> {
        let Value::EnumValue {
            enum_name,
            variant,
            mut values,
        } = value
        else {
            panic!("operation returned a non-Result value");
        };
        assert_eq!(enum_name, "Result");
        assert_eq!(variant, "Ok");
        let Value::Map(map) = values.remove(0) else {
            panic!("operation returned a non-map value");
        };
        map
    }

    fn result_error(value: Value) -> String {
        let Value::EnumValue {
            enum_name,
            variant,
            mut values,
        } = value
        else {
            panic!("operation returned a non-Result value");
        };
        assert_eq!(enum_name, "Result");
        assert_eq!(variant, "Err");
        let Value::String(error) = values.remove(0) else {
            panic!("operation returned a non-string error");
        };
        error
    }

    fn download_directory(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "ntnt-{name}-{}-{}",
            std::process::id(),
            DOWNLOAD_COUNTER.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn assert_no_download_temporary_file(directory: &Path) {
        let entries = std::fs::read_dir(directory)
            .expect("read download directory")
            .map(|entry| entry.expect("read directory entry").file_name())
            .collect::<Vec<_>>();
        assert!(
            entries
                .iter()
                .all(|name| !name.to_string_lossy().contains(".ntnt-download-")),
            "download left a temporary file behind: {entries:?}"
        );
    }

    fn fixture_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    fn accept_one(listener: TcpListener) -> TcpStream {
        listener.set_nonblocking(true).unwrap();
        fixture_runtime().block_on(async {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            let (stream, _) = tokio::time::timeout(HANG_GUARD, listener.accept())
                .await
                .expect("HTTP request never arrived")
                .unwrap();
            blocking_stream(stream.into_std().unwrap())
        })
    }

    fn raw_response_fixture(response: Vec<u8>) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind response fixture");
        let url = format!("http://{}/audio", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let mut stream = accept_one(listener);
            assert!(!read_fixture_request(&mut stream).is_empty());
            stream.write_all(&response).expect("write raw response");
        });
        (url, server)
    }

    fn binary_post_fixture(
        expected_body: &'static str,
        bytes: Vec<u8>,
        consumed: mpsc::Receiver<()>,
    ) -> (String, thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind binary fixture");
        let url = format!("http://{}/speech", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let mut stream = accept_one(listener);
            let request_text = read_fixture_request(&mut stream);
            assert!(request_text.starts_with("POST /speech HTTP/1.1"));
            assert!(request_text
                .to_ascii_lowercase()
                .contains("x-studio: sound-stage"));
            assert!(request_text.ends_with(expected_body));
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                bytes.len()
            )
            .expect("write binary headers");
            let split = bytes.len() / 2;
            stream
                .write_all(&bytes[..split])
                .expect("write first binary chunk");
            stream.flush().expect("flush first binary chunk");
            consumed
                .recv_timeout(HANG_GUARD)
                .expect("first chunk not written to disk");
            stream
                .write_all(&bytes[split..])
                .expect("write second binary chunk");
            request_text
        });
        (url, server)
    }

    struct RedirectFixture {
        url: String,
        source: ChainFixture,
        destination: ChainFixture,
    }

    impl RedirectFixture {
        fn finish(self) -> usize {
            assert_eq!(self.source.finish().len(), 1);
            self.destination.finish().len()
        }
    }

    fn redirect_fixture(status: u16) -> RedirectFixture {
        let destination = ChainFixture::new(|_, _| {
            "HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\ndestination".into()
        });
        let target = destination.url.replace("/start", "/private");
        let source = ChainFixture::new(move |_, _| redirect_response(status, &target));
        RedirectFixture {
            url: source.url.replace("/start", "/redirect"),
            source,
            destination,
        }
    }

    #[test]
    fn redirect_modes_validate_before_contact_and_reject_without_location() {
        let fixture = ChainFixture::new(|_, _| {
            "HTTP/1.1 302 Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
        });
        for mode in [Value::String("invalid-canary".into()), Value::Bool(true)] {
            let opts = HashMap::from([
                ("url".into(), Value::String(fixture.url.clone())),
                ("redirect".into(), mode),
            ]);
            assert!(http_fetch(&opts).is_err());
        }
        for (mode, alias) in [
            ("follow", false),
            ("manual", true),
            ("error", false),
            ("error", true),
        ] {
            let opts = HashMap::from([
                ("url".into(), Value::String(fixture.url.clone())),
                ("redirect".into(), Value::String(mode.into())),
                ("follow_redirects".into(), Value::Bool(alias)),
            ]);
            assert!(http_fetch(&opts).is_err());
        }
        assert_eq!(fixture.requests.lock().unwrap().len(), 0);
        for mode in ["manual", "error", "follow"] {
            let opts = HashMap::from([
                ("url".into(), Value::String(fixture.url.clone())),
                ("redirect".into(), Value::String(mode.into())),
            ]);
            let result = http_fetch(&opts).unwrap();
            if mode == "error" {
                assert!(result_error(result).contains("redirect"));
            } else {
                assert_eq!(response_status(result), 302);
            }
        }
        assert_eq!(fixture.finish().len(), 3);
    }

    #[test]
    fn secret_negotiation_headers_are_removed_on_origin_change() {
        for name in ["Accept", "Accept-Language", "User-Agent"] {
            let mut opts = HashMap::from([(
                "headers".into(),
                Value::Map(HashMap::from([(
                    name.into(),
                    Value::Secret(crate::interpreter::SecretValue::new("TEST", "canary").unwrap()),
                )])),
            )]);
            redirect_options(&mut opts, 302, true).unwrap();
            let Value::Map(headers) = &opts["headers"] else {
                panic!("headers")
            };
            assert!(headers.is_empty());
        }
    }

    #[test]
    fn secret_same_origin_development_redirect_preserves_values() {
        for status in [302, 307] {
            let fixture = ChainFixture::new(move |n, _| {
                if n == 0 {
                    redirect_response(status, "/final")
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
                }
            });
            let secret = Value::Secret(
                crate::interpreter::SecretValue::new("TEST", "secret-canary").unwrap(),
            );
            let mut opts = HashMap::from([
                ("url".into(), Value::String(fixture.url.clone())),
                (
                    "headers".into(),
                    Value::Map(HashMap::from([("X-Token".into(), secret.clone())])),
                ),
                (
                    "cookies".into(),
                    Value::Map(HashMap::from([("token".into(), secret.clone())])),
                ),
                (
                    "auth".into(),
                    Value::Map(HashMap::from([
                        ("user".into(), Value::String("user".into())),
                        ("pass".into(), secret.clone()),
                    ])),
                ),
            ]);
            if status == 307 {
                opts.insert("method".into(), Value::String("POST".into()));
                opts.insert("body".into(), secret);
            }
            let result = http_fetch_with_app_env(&opts, Some("development"));
            let requests = fixture.finish();
            assert_eq!(response_status(result.unwrap()), 200);
            assert_eq!(requests.len(), 2);
            for request in requests {
                assert!(request.contains("x-token: secret-canary"));
                assert!(request.contains("cookie: token=secret-canary"));
                assert!(request.contains("authorization: Basic dXNlcjpzZWNyZXQtY2FuYXJ5"));
                if status == 307 {
                    assert!(request.ends_with("secret-canary"));
                }
            }
        }
    }

    #[test]
    fn default_text_preserves_charset_and_bom_like_manual() {
        for (content_type, bytes, expected) in [
            (
                "text/plain; charset=\"windows-1252\"",
                vec![0x80, 0xe9],
                "€é",
            ),
            ("text/plain; charset=unknown", vec![0xc3, 0xa9, 0xff], "é�"),
            ("not a mime type", vec![0xc3], "�"),
            (
                "text/plain; charset=windows-1252",
                vec![0xef, 0xbb, 0xbf, b'a'],
                "a",
            ),
            ("text/plain", vec![0xff, 0xfe, b'a', 0], "a"),
            ("text/plain; charset=utf-8", vec![0xfe, 0xff, 0, b'b'], "b"),
        ] {
            for manual in [false, true] {
                let mut response = format!("HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", bytes.len()).into_bytes();
                response.extend_from_slice(&bytes);
                let (url, server) = raw_response_fixture(response);
                let mut opts = HashMap::from([("url".into(), Value::String(url))]);
                if manual {
                    opts.insert("redirect".into(), Value::String("manual".into()));
                }
                let result = http_fetch(&opts);
                server.join().unwrap();
                let map = result_map(result.unwrap());
                assert!(
                    matches!(&map["body"], Value::String(body) if body == expected),
                    "{content_type}, manual={manual}"
                );
            }
        }
    }

    #[test]
    fn download_status_errors_never_reflect_response_secrets() {
        let directory = download_directory("redacted-errors");
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("saved");
        for mode in ["manual", "follow", "error"] {
            for status in [302, 404, 500] {
                std::fs::write(&path, b"old").unwrap();
                let fixture = ChainFixture::new(move |_, _| {
                    format!("HTTP/1.1 {status} Error\r\nContent-Length: 14\r\nConnection: close\r\n\r\nreflect-canary")
                });
                let opts = HashMap::from([
                    ("url".into(), Value::String(fixture.url.clone())),
                    ("redirect".into(), Value::String(mode.into())),
                ]);
                let result = http_download(
                    &opts,
                    path.to_str().unwrap(),
                    DownloadOptions {
                        overwrite: true,
                        create_parent: false,
                    },
                );
                assert_eq!(fixture.finish().len(), 1);
                assert!(!result_error(result.unwrap()).contains("reflect-canary"));
                assert_eq!(std::fs::read(&path).unwrap(), b"old");
                assert_no_download_temporary_file(&directory);
            }
        }
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn request_errors_do_not_echo_url_or_method_canaries() {
        // Close after consuming the request; a released port could be reused.
        let (url, server) = raw_response_fixture(Vec::new());
        let error = result_error(http_get(&format!("{url}?query-canary")).unwrap());
        server.join().unwrap();
        assert!(error.contains("HTTP request failed"), "{error}");
        assert!(!error.contains("query-canary"));
        let fixture = ChainFixture::new(|_, _| panic!("invalid request contacted server"));
        let opts = HashMap::from([
            ("url".into(), Value::String(fixture.url.clone())),
            ("method".into(), Value::String("method-canary".into())),
        ]);
        let error = http_fetch(&opts).unwrap_err().to_string();
        assert!(!error.to_lowercase().contains("method-canary"));
        assert_eq!(fixture.finish().len(), 0);
    }

    #[test]
    fn only_userinfo_allows_a_null_error_extension() {
        use crate::stdlib::auth::{exchange_code_for_tokens, fetch_userinfo, ProviderConfig};
        let (fixture, _roots) = ChainFixture::tls(|n, _| {
            let body = match n {
                0 => r#"{"access_token":"fixture","error":null}"#,
                1 => r#"{"sub":"reader","error":"denied"}"#,
                _ => r#"{"sub":"reader","error":null}"#,
            };
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        });
        let provider = ProviderConfig {
            token_url: fixture.url.clone(),
            userinfo_url: fixture.url.clone(),
            ..Default::default()
        };
        assert!(
            exchange_code_for_tokens(&provider, "fixture", "http://localhost/callback", None)
                .is_err()
        );
        assert!(fetch_userinfo(&provider, "fixture").is_err());
        let profile = fetch_userinfo(&provider, "fixture").unwrap();
        assert!(matches!(profile.get("sub"), Some(Value::String(sub)) if sub == "reader"));
        assert_eq!(fixture.finish().len(), 3);
    }

    #[test]
    fn oauth_refresh_uses_verified_tls_and_does_not_follow_a_redirect() {
        use crate::stdlib::auth::{refresh_access_token, ProviderConfig};
        let (fixture, _roots) = ChainFixture::tls(|n, _| {
            if n == 1 {
                return redirect_response(307, "/another");
            }
            let body = r#"{"access_token":"fixture","expires_in":42}"#;
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        });
        let mut provider = ProviderConfig {
            token_url: fixture.url.clone(),
            ..Default::default()
        };
        let response = refresh_access_token(&provider, "fixture").unwrap();
        assert_eq!(response.expires_in, Some(42));
        assert!(response.refresh_token.is_none());
        let rejected = refresh_access_token(&provider, "fixture").unwrap_err();
        assert!(rejected.to_string().contains("HTTP 307"));
        provider.token_url = fixture.url.replace("localhost", "127.0.0.1");
        assert!(refresh_access_token(&provider, "fixture").is_err());
        let requests = fixture.finish();
        assert_eq!(requests.len(), 2);
        assert!(requests
            .iter()
            .all(|r| r.starts_with("POST /start ") && r.contains("grant_type=refresh_token")));
    }

    #[test]
    fn trusted_tls_secret_redirects_and_hostname_verification() {
        for status in [302, 307] {
            let (fixture, _roots) = ChainFixture::tls(move |n, _| {
                if n == 0 {
                    redirect_response(status, "/final")
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
                }
            });
            let secret =
                Value::Secret(crate::interpreter::SecretValue::new("TEST", "tls-canary").unwrap());
            let mut opts = HashMap::from([
                ("url".into(), Value::String(fixture.url.clone())),
                (
                    "headers".into(),
                    Value::Map(HashMap::from([("X-Token".into(), secret.clone())])),
                ),
                (
                    "cookies".into(),
                    Value::Map(HashMap::from([("token".into(), secret.clone())])),
                ),
                (
                    "auth".into(),
                    Value::Map(HashMap::from([
                        ("user".into(), Value::String("user".into())),
                        ("pass".into(), secret.clone()),
                    ])),
                ),
            ]);
            if status == 307 {
                opts.insert("method".into(), Value::String("POST".into()));
                opts.insert(
                    "json".into(),
                    Value::Map(HashMap::from([("token".into(), secret)])),
                );
            }
            let result = http_fetch_with_app_env(&opts, None);
            let requests = fixture.finish();
            assert_eq!(response_status(result.unwrap()), 200);
            assert_eq!(requests.len(), 2);
            for request in requests {
                assert!(request.contains("x-token: tls-canary"));
                assert!(request.contains("cookie: token=tls-canary"));
                assert!(request.contains("authorization: Basic dXNlcjp0bHMtY2FuYXJ5"));
                if status == 307 {
                    assert!(request.ends_with("{\"token\":\"tls-canary\"}"));
                }
            }
        }
        let (fixture, _roots) =
            ChainFixture::tls(|_, _| "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".into());
        let result = http_get(&fixture.url.replace("localhost", "127.0.0.1"));
        assert!(result_error(result.unwrap()).contains("HTTP request failed"));
        assert!(
            fixture.finish().is_empty(),
            "wrong hostname must not send HTTP"
        );
    }

    #[test]
    fn tls_cross_origin_secret_credentials_never_return() {
        for name in ["Accept", "Accept-Language", "User-Agent"] {
            let back = Arc::new(Mutex::new(String::new()));
            let return_url = back.clone();
            let (destination, _destination_roots) =
                ChainFixture::tls(move |_, _| redirect_response(302, &return_url.lock().unwrap()));
            let target = destination.url.clone();
            let (source, _source_roots) = ChainFixture::tls(move |n, _| {
                if n == 0 {
                    redirect_response(302, &target)
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
                }
            });
            *back.lock().unwrap() = source.url.replace("/start", "/return");
            let secret = Value::Secret(
                crate::interpreter::SecretValue::new("TEST", "origin-canary").unwrap(),
            );
            let opts = HashMap::from([
                ("url".into(), Value::String(source.url.clone())),
                (
                    "headers".into(),
                    Value::Map(HashMap::from([
                        (name.into(), secret.clone()),
                        ("X-Private".into(), Value::String("plain-canary".into())),
                    ])),
                ),
                (
                    "cookies".into(),
                    Value::Map(HashMap::from([("token".into(), secret.clone())])),
                ),
                (
                    "auth".into(),
                    Value::Map(HashMap::from([
                        ("user".into(), Value::String("user".into())),
                        ("pass".into(), secret),
                    ])),
                ),
            ]);
            let result = http_fetch_with_app_env(&opts, None);
            let requests = source.finish();
            let targets = destination.finish();
            assert_eq!(response_status(result.unwrap()), 200);
            assert_eq!(requests.len(), 2);
            assert_eq!(targets.len(), 1);
            assert!(requests[0].contains("origin-canary"));
            for request in [&requests[1], &targets[0]] {
                assert!(!request.contains("origin-canary"));
                assert!(!request.contains("plain-canary"));
                assert!(!request.to_lowercase().contains("authorization:"));
                assert!(!request.to_lowercase().contains("cookie:"));
            }
        }
    }

    #[test]
    fn error_mode_redirect_status_matrix_and_final_404() {
        for status in [301, 302, 303, 307, 308] {
            for location in [
                None,
                Some("/final"),
                Some("http://user:location-canary@localhost/"),
            ] {
                let fixture = ChainFixture::new(move |_, _| {
                    match location {
                    Some(location) => redirect_response(status, location),
                    None => format!("HTTP/1.1 {status} Redirect\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"),
                }
                });
                let opts = HashMap::from([
                    ("url".into(), Value::String(fixture.url.clone())),
                    ("redirect".into(), Value::String("error".into())),
                ]);
                let error = result_error(http_fetch(&opts).unwrap());
                assert!(error.contains("next request was not sent"));
                assert!(!error.contains("location-canary"));
                assert_eq!(fixture.finish().len(), 1);
            }
        }
        for status in [304, 404] {
            let fixture = ChainFixture::new(move |_, _| redirect_response(status, "/unused"));
            let opts = HashMap::from([
                ("url".into(), Value::String(fixture.url.clone())),
                ("redirect".into(), Value::String("error".into())),
            ]);
            assert_eq!(response_status(http_fetch(&opts).unwrap()), status as i64);
            assert_eq!(fixture.finish().len(), 1);
        }
        let fixture = ChainFixture::new(|n, _| {
            if n == 0 {
                redirect_response(302, "/missing")
            } else {
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
            }
        });
        let map = result_map(http_get(&fixture.url).unwrap());
        assert!(matches!(map["status"], Value::Int(404)));
        assert!(matches!(map["ok"], Value::Bool(false)));
        assert!(matches!(map["redirected"], Value::Bool(true)));
        assert!(matches!(&map["url"], Value::String(url) if url.ends_with("/missing")));
        assert_eq!(fixture.finish().len(), 2);
        assert_eq!(
            redirect_url("https://EXAMPLE.com:443/a").unwrap().origin(),
            redirect_url("https://example.com/b").unwrap().origin()
        );
    }

    #[test]
    fn cross_origin_get303_and_secret_body_replay_never_contact_target() {
        for field in ["body", "json", "form"] {
            for (status, method) in [(303, "GET"), (307, "POST"), (308, "POST")] {
                let target = ChainFixture::new(|_, _| panic!("body replay reached target"));
                let url = target.url.clone();
                let source = ChainFixture::new(move |_, _| redirect_response(status, &url));
                let secret = Value::Secret(
                    crate::interpreter::SecretValue::new("TEST", "body-canary").unwrap(),
                );
                let body = if field == "body" {
                    secret
                } else {
                    Value::Map(HashMap::from([("token".into(), secret)]))
                };
                let opts = HashMap::from([
                    ("url".into(), Value::String(source.url.clone())),
                    ("method".into(), Value::String(method.into())),
                    (field.into(), body),
                ]);
                let result = http_fetch_with_app_env(&opts, Some("development"));
                assert_eq!(source.finish().len(), 1);
                assert!(target.finish().is_empty());
                let error = result_error(result.unwrap());
                assert!(error.contains("replay"));
                assert!(error.contains("next request was not sent"));
                assert!(!error.contains("body-canary"));
            }
        }
        let target = ChainFixture::new(|_, _| panic!("downgrade reached target"));
        let url = target.url.clone();
        let (source, _roots) = ChainFixture::tls(move |_, _| redirect_response(302, &url));
        assert!(result_error(http_get(&source.url).unwrap()).contains("downgrade"));
        assert_eq!(source.finish().len(), 1);
        assert!(target.finish().is_empty());
    }

    #[test]
    fn decoder_exact_caps_chunk_boundaries_and_expiry() {
        let policy = RedirectPolicy::parse(&HashMap::new()).unwrap();
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            "text/plain; charset=windows-1252".parse().unwrap(),
        );
        assert_eq!(
            decode_http_text(&[0x80], &headers, policy, 3)
                .unwrap()
                .unwrap(),
            "€"
        );
        assert!(decode_http_text(&[0x80], &headers, policy, 2)
            .unwrap()
            .unwrap_err()
            .contains("large"));
        headers.clear();
        let mut bytes = vec![b'a'; 1023];
        bytes.extend_from_slice("é".as_bytes());
        bytes.extend_from_slice(&vec![b'z'; 9000]);
        bytes.push(0xc3);
        let expected = format!("{}é{}�", "a".repeat(1023), "z".repeat(9000));
        assert_eq!(
            decode_http_text(&bytes, &headers, policy, expected.len())
                .unwrap()
                .unwrap(),
            expected
        );
        assert!(
            decode_http_text(&bytes, &headers, policy, expected.len() - 1)
                .unwrap()
                .is_err()
        );
        let expired = RedirectPolicy {
            deadline: Some(Instant::now()),
            ..policy
        };
        assert!(decode_http_text(&[], &headers, expired, 0)
            .unwrap()
            .unwrap_err()
            .contains("timeout"));
    }

    #[test]
    fn default_body_limits_preserve_manual_inverse() {
        if run_http_environment_case("default_body_limits_preserve_manual_inverse") {
            return;
        }
        std::env::set_var("NTNT_MAX_RESPONSE_SIZE", "8");
        for mode in ["follow", "error", "manual"] {
            let (url, server) = raw_response_fixture(
                b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\n123456789"
                    .to_vec(),
            );
            let opts = HashMap::from([
                ("url".into(), Value::String(url)),
                ("redirect".into(), Value::String(mode.into())),
            ]);
            let result = http_fetch(&opts).unwrap();
            server.join().unwrap();
            if mode == "manual" {
                assert_eq!(response_status(result), 200);
            } else {
                assert!(result_error(result).contains("large"));
            }
        }
    }

    // reqwest's blocking client owns a separate runtime. Move only the NTNT
    // chain clock and inspect the actual request's budget before substituting
    // a watchdog for the real socket timer in these tests.
    pub(super) struct ChainClock {
        now: Arc<Mutex<Instant>>,
        budgets: std::cell::RefCell<Vec<Duration>>,
    }

    tokio::task_local! {
        pub(super) static CLOCK: ChainClock;
        pub(super) static ON_CHUNK: Box<dyn Fn(usize)>;
    }

    impl ChainClock {
        pub(super) fn now(&self) -> Instant {
            *self.now.lock().unwrap()
        }

        pub(super) fn record(&self, request: &reqwest::blocking::RequestBuilder) {
            let built = request.try_clone().unwrap().build().unwrap();
            self.budgets
                .borrow_mut()
                .push(*built.timeout().expect("missing chain budget"));
        }
    }

    fn with_clock<T>(
        now: Arc<Mutex<Instant>>,
        expected: &[Duration],
        run: impl FnOnce() -> T,
    ) -> T {
        CLOCK.sync_scope(
            ChainClock {
                now,
                budgets: Default::default(),
            },
            || {
                let result = run();
                CLOCK.with(|clock| assert_eq!(clock.budgets.borrow().as_slice(), expected));
                result
            },
        )
    }

    #[test]
    fn aggregate_deadline_includes_headers_and_body() {
        for body_ms in [399, 400] {
            let now = Arc::new(Mutex::new(Instant::now()));
            let server = now.clone();
            let source = ChainFixture::new(move |_, _| {
                *server.lock().unwrap() += Duration::from_millis(600);
                "HTTP/1.1 200 OK\r\nContent-Length: 1\r\nConnection: close\r\n\r\nx".into()
            });
            let mut opts = source.options();
            opts.insert("timeout".into(), Value::Int(1));
            let body = now.clone();
            let result = with_clock(now, &[Duration::from_secs(1)], || {
                ON_CHUNK
                    .sync_scope(
                        Box::new(move |n| {
                            assert_eq!(n, 1);
                            *body.lock().unwrap() += Duration::from_millis(body_ms);
                        }),
                        || http_fetch(&opts),
                    )
                    .unwrap()
            });
            assert_eq!(source.finish().len(), 1);
            if body_ms == 399 {
                assert!(matches!(&result_map(result)["body"], Value::String(s) if s == "x"));
            } else {
                assert_eq!(
                    result_error(result),
                    "Failed to read response body: HTTP chain timeout"
                );
            }
        }
    }

    #[test]
    fn redirected_chunked_text_handles_split_bom_and_charset() {
        // The UTF-16 BOM and code unit are split across HTTP payload chunks.
        let response = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=windows-1252\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n1\r\n\xff\r\n1\r\n\xfe\r\n1\r\na\r\n1\r\n\x00\r\n0\r\n\r\n".to_vec();
        let (url, server) = raw_response_fixture(response);
        let source = ChainFixture::new(move |_, _| redirect_response(302, &url));
        let map = result_map(http_get(&source.url).unwrap());
        server.join().unwrap();
        assert_eq!(source.finish().len(), 1);
        assert!(matches!(&map["body"], Value::String(body) if body == "a"));
        assert!(matches!(map["redirected"], Value::Bool(true)));
    }

    // More than one transfer buffer: cancellation must win before a second
    // chunk is consumed, not just at the final response or rename check.
    fn cancel_after_first_chunk(
        run: impl FnOnce(&HashMap<String, Value>) -> Result<Value>,
    ) -> IntentError {
        use crate::stdlib::concurrent::{CancelToken, CURRENT_CANCEL_TOKEN};
        const SIZE: usize = 64 * 1024 + 1;
        let source = ChainFixture::new(|_, _| {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {SIZE}\r\nConnection: close\r\n\r\n{}",
                "x".repeat(SIZE)
            )
        });
        let token = Arc::new(CancelToken::new());
        let old = CURRENT_CANCEL_TOKEN.with(|current| current.replace(Some(token.clone())));
        let cancel = token.clone();
        let result = with_clock(
            Arc::new(Mutex::new(Instant::now())),
            &[Duration::from_secs(30)],
            || {
                ON_CHUNK.sync_scope(
                    Box::new(move |n| {
                        assert!((1..SIZE).contains(&n));
                        assert!(
                            !cancel.is_cancelled(),
                            "consumed another chunk after cancellation"
                        );
                        cancel.cancel();
                    }),
                    || run(&source.options()),
                )
            },
        );
        CURRENT_CANCEL_TOKEN.with(|current| current.replace(old));
        assert_eq!(source.finish().len(), 1);
        assert!(token.is_cancelled(), "no transfer progress");
        result.expect_err("cancelled transfer must raise a runtime error")
    }

    #[test]
    fn fetch_cancellation_during_body_consumption_is_observed() {
        let error = cancel_after_first_chunk(http_fetch);
        assert!(error.to_string().contains("Task cancelled"));
    }

    #[test]
    fn manual_invalid_scheme_diagnostic_is_redacted() {
        let opts = HashMap::from([
            (
                "url".into(),
                Value::String("scheme-canary://example.com/query-canary".into()),
            ),
            ("redirect".into(), Value::String("manual".into())),
        ]);
        let error = result_error(http_fetch(&opts).unwrap());
        assert!(error.contains("scheme"));
        assert!(!error.contains("scheme-canary"));
        assert!(!error.contains("query-canary"));
    }

    #[test]
    fn string_fetch_preserves_legacy_cookie_response_shape() {
        let (url, server) = raw_response_fixture(b"HTTP/1.1 200 OK\r\nSet-Cookie: session=value\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec());
        let map = result_map(http_get(&url).unwrap());
        server.join().unwrap();
        assert!(!map.contains_key("cookies"));
        assert!(
            matches!(&map["headers"], Value::Map(headers) if headers.contains_key("set-cookie"))
        );
    }

    #[test]
    fn public_fetch_follows_by_default() {
        let fixture = ChainFixture::new(|n, _| {
            if n == 0 {
                redirect_response(302, "/final")
            } else {
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".into()
            }
        });
        let result = http_get(&fixture.url).unwrap();
        let requests = fixture.finish();
        assert_eq!(response_status(result), 200);
        assert_eq!(requests.len(), 2);
        assert!(requests[1].starts_with("GET /final "));
    }

    #[test]
    fn fetch_options_manual_does_not_follow_redirects() {
        for status in [301, 302, 303, 307, 308] {
            let fixture = redirect_fixture(status);
            let mut options = HashMap::from([
                ("url".to_string(), Value::String(fixture.url.clone())),
                ("redirect".into(), Value::String("manual".into())),
            ]);
            if status == 307 || status == 308 {
                options.insert("method".to_string(), Value::String("POST".to_string()));
                options.insert(
                    "body".to_string(),
                    Value::String("redirect-body-canary".to_string()),
                );
            }
            let result = http_fetch(&options).expect("fetch should return a Result value");

            assert_eq!(response_status(result), status as i64);
            assert_eq!(fixture.finish(), 0, "must not follow {status} redirect");
        }
    }

    #[test]
    fn fetch_string_follows_redirects_by_default() {
        for status in [301, 302, 303, 307, 308] {
            let fixture = redirect_fixture(status);
            let result = http_get(&fixture.url).expect("fetch should return a Result value");

            assert_eq!(response_status(result), 200);
            assert_eq!(fixture.finish(), 1, "must follow {status} redirect");
        }
    }

    #[test]
    fn cache_misses_follow_redirects_by_default() {
        for status in [301, 302, 303, 307, 308] {
            let fixture = redirect_fixture(status);
            let cache_id = get_next_cache_id();
            CACHE_REGISTRY
                .lock()
                .expect("cache registry")
                .insert(cache_id, ResponseCache::new(60));

            let result = cache_fetch(cache_id, &fixture.url, None)
                .expect("cache fetch should return a Result value");

            CACHE_REGISTRY
                .lock()
                .expect("cache registry")
                .remove(&cache_id);
            assert_eq!(response_status(result), 200);
            assert_eq!(fixture.finish(), 1, "must follow {status} redirect");
        }
    }

    #[test]
    fn chain_fixture_reads_delayed_request_on_nonblocking_accepted_socket() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client =
            TcpStream::connect_timeout(&listener.local_addr().unwrap(), HANG_GUARD).unwrap();
        client.set_write_timeout(Some(HANG_GUARD)).unwrap();
        // Tokio hands back a nonblocking socket on every platform. Inspect its
        // normalized mode before the client can put any bytes on the wire.
        let mut server = accept_one(listener);
        #[cfg(unix)]
        assert!(!socket2::SockRef::from(&server).nonblocking().unwrap());
        let request = "GET /delayed HTTP/1.1\r\nHost: localhost\r\n\r\n";
        client.write_all(request.as_bytes()).unwrap();
        assert_eq!(read_fixture_request(&mut server), request);
    }

    #[test]
    fn incomplete_fixture_request_stops_on_either_socket_timeout() {
        struct Timeout(std::io::ErrorKind);
        impl Read for Timeout {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(self.0.into())
            }
        }
        let partial = "POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5\r\n\r\nx";
        for kind in [std::io::ErrorKind::WouldBlock, std::io::ErrorKind::TimedOut] {
            let mut input = partial.as_bytes().chain(Timeout(kind));
            assert_eq!(read_fixture_request(&mut input), partial);
        }
    }

    #[test]
    fn shutdown_counts_a_request_queued_before_listener_registration() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut client =
            TcpStream::connect_timeout(&listener.local_addr().unwrap(), HANG_GUARD).unwrap();
        client.set_write_timeout(Some(HANG_GUARD)).unwrap();
        let request = "GET /queued HTTP/1.1\r\nHost: localhost\r\n\r\n";
        client.write_all(request.as_bytes()).unwrap();
        let (stop, done) = tokio::sync::oneshot::channel();
        stop.send(()).unwrap();
        let mut received = Vec::new();
        serve_connections(listener, done, |mut stream| {
            received.push(read_fixture_request(&mut stream));
        });
        assert_eq!(received, [request]);
    }

    struct ChainFixture {
        url: String,
        requests: Arc<Mutex<Vec<String>>>,
        stop: tokio::sync::oneshot::Sender<()>,
        server: thread::JoinHandle<()>,
    }

    struct TestRoots(Vec<reqwest::Certificate>);
    impl Drop for TestRoots {
        fn drop(&mut self) {
            HTTP_TEST_ROOTS.with(|roots| *roots.borrow_mut() = std::mem::take(&mut self.0));
        }
    }

    impl ChainFixture {
        fn new(respond: impl Fn(usize, &str) -> String + Send + 'static) -> Self {
            Self::with_tls(respond, None)
        }
        fn tls(respond: impl Fn(usize, &str) -> String + Send + 'static) -> (Self, TestRoots) {
            let key = rcgen::KeyPair::generate().unwrap();
            let mut params = rcgen::CertificateParams::default();
            params.distinguished_name.push(
                rcgen::DnType::CommonName,
                format!(
                    "NTNT fixture root {}",
                    DOWNLOAD_COUNTER.fetch_add(1, Ordering::SeqCst)
                ),
            );
            params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
            params.key_usages = vec![rcgen::KeyUsagePurpose::KeyCertSign];
            let ca = params.self_signed(&key).unwrap();
            let leaf_key = rcgen::KeyPair::generate().unwrap();
            let leaf = rcgen::CertificateParams::new(vec!["localhost".into()])
                .unwrap()
                .signed_by(&leaf_key, &ca, &key)
                .unwrap();
            let config = rustls::ServerConfig::builder_with_provider(Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![leaf.der().clone(), ca.der().clone()],
                rustls_pki_types::PrivatePkcs8KeyDer::from(leaf_key.serialize_der()).into(),
            )
            .unwrap();
            let previous = HTTP_TEST_ROOTS.with(|roots| {
                let previous = roots.borrow().clone();
                roots
                    .borrow_mut()
                    .push(reqwest::Certificate::from_der(ca.der()).unwrap());
                previous
            });
            (
                Self::with_tls(respond, Some(Arc::new(config))),
                TestRoots(previous),
            )
        }
        fn with_tls(
            respond: impl Fn(usize, &str) -> String + Send + 'static,
            tls: Option<Arc<rustls::ServerConfig>>,
        ) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let url = if tls.is_some() {
                format!(
                    "https://localhost:{}/start",
                    listener.local_addr().unwrap().port()
                )
            } else {
                format!("http://{}/start", listener.local_addr().unwrap())
            };
            let requests = Arc::new(Mutex::new(Vec::new()));
            let captured = requests.clone();
            let (stop, done) = tokio::sync::oneshot::channel();
            let server = thread::spawn(move || {
                serve_connections(listener, done, |mut stream| {
                    let mut tls_stream = tls.as_ref().map(|config| {
                        rustls::StreamOwned::new(
                            rustls::ServerConnection::new(config.clone()).unwrap(),
                            stream.try_clone().unwrap(),
                        )
                    });
                    let request = match tls_stream.as_mut() {
                        Some(stream) => read_fixture_request(stream),
                        None => read_fixture_request(&mut stream),
                    };
                    if request.is_empty() {
                        return;
                    }
                    let mut requests = captured.lock().unwrap();
                    let n = requests.len();
                    requests.push(request.clone());
                    drop(requests);
                    let response = respond(n, &request);
                    match tls_stream.as_mut() {
                        Some(stream) => {
                            let _ = stream.write_all(response.as_bytes());
                        }
                        None => {
                            let _ = stream.write_all(response.as_bytes());
                        }
                    }
                });
            });
            Self {
                url,
                requests,
                stop,
                server,
            }
        }
        fn finish(self) -> Vec<String> {
            let _ = self.stop.send(());
            self.server.join().unwrap();
            Arc::try_unwrap(self.requests)
                .unwrap()
                .into_inner()
                .unwrap()
        }
        fn options(&self) -> HashMap<String, Value> {
            HashMap::from([
                ("url".into(), Value::String(self.url.clone())),
                ("follow_redirects".into(), Value::Bool(true)),
            ])
        }
    }

    fn redirect_response(status: u16, location: &str) -> String {
        format!("HTTP/1.1 {status} Redirect\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
    }

    #[test]
    fn file_download_hashes_exact_committed_bytes() {
        if run_http_environment_case("file_download_hashes_exact_committed_bytes") {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("object");
        for bytes in [vec![], [0, 0xff, 0x80, 1].repeat(40_001)] {
            let chain = HttpResponse {
                response: axum::http::Response::new(bytes.clone()).into(),
                policy: RedirectPolicy::parse(&HashMap::new()).unwrap(),
                hops: 0,
            };
            let options = DownloadOptions {
                overwrite: true,
                create_parent: false,
            };
            let info = result_map(save_download(chain, path.to_str().unwrap(), options).unwrap());
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
            assert_eq!(
                info["sha256"].to_string(),
                hex::encode(Sha256::digest(&bytes))
            );
            assert_eq!(info["bytes_written"].to_string(), bytes.len().to_string());
        }
    }

    #[test]
    fn file_body_preparation_streams_only_the_original_length() {
        if run_http_environment_case("file_body_preparation_streams_only_the_original_length") {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("source");
        let opts = HashMap::from([
            ("url".into(), Value::String("http://127.0.0.1/".into())),
            ("method".into(), Value::String("PUT".into())),
            (
                "body_file".into(),
                Value::String(path.to_string_lossy().into_owned()),
            ),
        ]);
        assert!(
            matches!(prepare_http_request(&opts, None, false).unwrap(), Err(message) if message.contains("body_file") && message.contains("source"))
        );
        for bytes in [vec![], [0, 0xff, 0x80, 1].repeat(40_001)] {
            std::fs::write(&path, &bytes).unwrap();
            let prepared = prepare_http_request(&opts, None, false).unwrap().unwrap();
            let mut request = prepared.request.build().unwrap();
            let body = request.body_mut().as_mut().unwrap();
            assert!(
                body.as_bytes().is_none(),
                "a file upload must stay streamed"
            );
            OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap()
                .write_all(b"extra")
                .unwrap();
            assert_eq!(body.buffer().unwrap(), bytes);
        }
        let prepared = prepare_http_request(&opts, None, false).unwrap().unwrap();
        std::fs::write(path, []).unwrap();
        let mut request = prepared.request.build().unwrap();
        assert!(request.body_mut().as_mut().unwrap().buffer().is_err());
    }

    #[test]
    fn file_body_retries_an_interrupted_read_without_replaying_bytes() {
        struct InterruptOnce(bool);
        impl Read for InterruptOnce {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if std::mem::take(&mut self.0) {
                    return Err(std::io::ErrorKind::Interrupted.into());
                }
                b"part".as_slice().read(buf)
            }
        }
        let mut body = FileBody(InterruptOnce(true).take(4));
        let mut bytes = [0; 8];
        assert_eq!(body.read(&mut bytes).unwrap(), 4);
        assert_eq!(&bytes[..4], b"part");
        assert_eq!(body.read(&mut bytes).unwrap(), 0);
    }

    #[test]
    fn file_body_checks_for_cancellation_between_reads() {
        use crate::stdlib::concurrent::{CancelToken, CURRENT_CANCEL_TOKEN};
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("part");
        std::fs::write(&path, b"ab").unwrap();
        let mut body = FileBody(std::fs::File::open(path).unwrap().take(2));
        assert_eq!(body.read(&mut [0]).unwrap(), 1);
        let token = Arc::new(CancelToken::new());
        token.cancel();
        let previous = CURRENT_CANCEL_TOKEN.with(|current| current.replace(Some(token)));
        let result = body.read(&mut [0]);
        CURRENT_CANCEL_TOKEN.with(|current| current.replace(previous));
        assert!(result.unwrap_err().to_string().contains("cancelled"));
    }

    #[test]
    fn file_body_rejects_ambiguous_options_before_opening_a_file() {
        let opts = HashMap::from([
            ("url".into(), Value::String("http://127.0.0.1/".into())),
            ("body_file".into(), Value::String("missing".into())),
        ]);
        for key in ["body", "form", "json", "body_file"] {
            let mut invalid = opts.clone();
            invalid.insert(key.into(), Value::Int(1));
            assert!(http_fetch(&invalid)
                .unwrap_err()
                .to_string()
                .contains("body_file"));
        }
        for key in ["cOntent-Length", "TRANSFER-encoding"] {
            let mut invalid = opts.clone();
            invalid.insert(
                "headers".into(),
                Value::Map(HashMap::from([(key.into(), Value::String("1".into()))])),
            );
            assert!(http_fetch(&invalid)
                .unwrap_err()
                .to_string()
                .contains("body_file"));
        }
        assert!(cache_fetch(0, "http://127.0.0.1/", Some(&opts)).is_err());
        assert!(download_from_args(&[Value::Map(opts), Value::String("unused".into())]).is_err());
    }

    #[test]
    fn file_body_redirects_drop_the_body_or_refuse_replay() {
        for changed in [false, true] {
            for (method, status, converts) in [
                ("PUT", 301, false),
                ("PUT", 302, false),
                ("PUT", 307, false),
                ("POST", 308, false),
                ("GET", 303, false),
                ("HEAD", 303, false),
                ("PUT", 303, true),
                ("POST", 301, true),
                ("POST", 302, true),
            ] {
                let mut opts = HashMap::from([
                    ("method".into(), Value::String(method.into())),
                    ("body_file".into(), Value::String("source".into())),
                    (
                        "headers".into(),
                        Value::Map(HashMap::from([(
                            "Content-Type".into(),
                            Value::String("application/octet-stream".into()),
                        )])),
                    ),
                ]);
                let result = redirect_options(&mut opts, status, changed);
                if converts {
                    result.unwrap();
                    assert_eq!(opts["method"].to_string(), "GET");
                    assert!(!opts.contains_key("body_file"));
                    assert!(matches!(&opts["headers"], Value::Map(headers) if headers.is_empty()));
                } else {
                    assert!(result.unwrap_err().contains("replay"));
                }
            }
        }
    }

    #[test]
    fn file_body_task_upload_uses_script_path() {
        if run_http_environment_case("file_body_task_upload_uses_script_path") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("upload.part"), b"script contents").unwrap();
        let script = dir.path().join("upload.tnt");
        std::fs::write(&script,r#"
import { fetch } from "std/http"
import { spawn, await_task } from "std/concurrent"
let task = spawn(fn() { unwrap(fetch(map { "url": target, "method": "PUT", "body_file": "upload.part" }))["status"] })
unwrap(await_task(task))
"#).unwrap();
        let fixture = ChainFixture::new(|_, _| {
            "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
        });
        let mut interp = crate::interpreter::Interpreter::new();
        interp.define_global("target".into(), Value::String(fixture.url.clone()));
        let source = crate::source::SourceFile::read(script).unwrap();
        let result = interp.eval_source(&source.parse().unwrap());
        let requests = fixture.finish();
        assert!(matches!(result, Ok(Value::Int(200))), "{result:?}");
        assert_eq!(requests.len(), 1);
        assert!(requests[0].ends_with("\r\n\r\nscript contents"));
    }

    #[test]
    fn file_body_loopback_refuses_replay_and_follows_bodyless_get() {
        if run_http_environment_case("file_body_loopback_refuses_replay_and_follows_bodyless_get") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("part"), b"a\0bc").unwrap();
        let script = dir.path().join("upload.tnt");
        std::fs::write(
            &script,
            r#"
import { fetch } from "std/http"
fetch(target, map { "method": "PUT", "body_file": "part" })
"#,
        )
        .unwrap();
        let file = crate::source::SourceFile::read(script).unwrap();
        let parsed = file.parse().unwrap();
        for status in [307, 308, 303] {
            let fixture = ChainFixture::new(move |n, _| {
                if n == 0 {
                    redirect_response(status, "/final")
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
                }
            });
            let mut interpreter = crate::interpreter::Interpreter::new();
            interpreter.define_global("target".into(), Value::String(fixture.url.clone()));
            let result = interpreter.eval_source(&parsed).unwrap();
            let requests = fixture.finish();
            assert!(requests[0].starts_with("PUT /start "));
            assert!(requests[0]
                .to_lowercase()
                .contains("\r\ncontent-length: 4\r\n"));
            assert!(!requests[0].to_lowercase().contains("transfer-encoding:"));
            assert!(requests[0].ends_with("\r\n\r\na\0bc"));
            if status == 303 {
                assert_eq!(response_status(result), 200);
                assert_eq!(requests.len(), 2);
                assert!(requests[1].starts_with("GET /final "));
                assert!(requests[1].ends_with("\r\n\r\n"));
            } else {
                assert!(result_error(result).contains("replay"));
                assert_eq!(requests.len(), 1);
            }
        }
    }

    #[test]
    fn safe_redirect_same_url_method_changes_and_cycle_inverses() {
        for status in [301, 302, 303] {
            let fixture = ChainFixture::new(move |n, _| {
                if n == 0 {
                    redirect_response(status, "/start")
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".into()
                }
            });
            let initial_url = fixture.url.clone();
            let options = HashMap::from([
                ("url".into(), Value::String(initial_url.clone())),
                ("method".into(), Value::String("post".into())),
                ("body".into(), Value::String("payload".into())),
                (
                    "headers".into(),
                    Value::Map(HashMap::from([(
                        "Content-Type".into(),
                        Value::String("text/plain".into()),
                    )])),
                ),
            ]);
            let result = http_fetch(&options);
            let requests = fixture.finish();
            let response = result_map(result.unwrap());
            assert!(matches!(response["status"], Value::Int(200)));
            assert!(matches!(response["redirected"], Value::Bool(true)));
            assert!(matches!(&response["url"], Value::String(url) if url == &initial_url));
            assert_eq!(requests.len(), 2, "status {status}");
            assert!(requests[0].starts_with("POST /start "));
            assert!(requests[0].ends_with("payload"));
            assert!(requests[1].starts_with("GET /start "));
            assert!(!requests[1].to_ascii_lowercase().contains("content-type:"));
            assert!(!requests[1].contains("payload"));
        }
        for (method, status) in [("GET", 303), ("POST", 307), ("POST", 308)] {
            let fixture = ChainFixture::new(move |_, _| redirect_response(status, "/start"));
            let mut options = fixture.options();
            options.insert("method".into(), Value::String(method.into()));
            let result = http_fetch(&options);
            let requests = fixture.finish();
            assert!(result_error(result.unwrap()).contains("cycle"));
            assert_eq!(requests.len(), 1, "unchanged {method} {status}");
        }
    }

    #[test]
    fn safe_redirect_limits_and_cycles() {
        let fixture = ChainFixture::new(|n, _| redirect_response(302, &format!("/hop{n}")));
        let mut opts = fixture.options();
        opts.insert("max_redirects".into(), Value::Int(1));
        let result = http_fetch(&opts);
        let requests = fixture.finish();
        assert!(result_error(result.unwrap()).contains("limit"));
        assert_eq!(requests.len(), 2);
        let fixture = ChainFixture::new(|_, _| redirect_response(303, "/start#fragment"));
        let result = http_fetch(&fixture.options());
        let requests = fixture.finish();
        assert!(result_error(result.unwrap()).contains("cycle"));
        assert_eq!(requests.len(), 1);
    }

    #[test]
    fn safe_redirect_rejects_invalid_locations_before_destination() {
        for location in [
            "".to_string(),
            "x".repeat(8193),
            "/final\r\nLocation: /other".into(),
            "file:///tmp/blocked".into(),
            "http://user:pass@127.0.0.1:1/".into(),
        ] {
            let fixture = ChainFixture::new(move |_, _| redirect_response(302, &location));
            let result = http_fetch(&fixture.options());
            let requests = fixture.finish();
            assert!(!result_error(result.unwrap()).is_empty());
            assert_eq!(requests.len(), 1);
        }
    }

    #[test]
    fn safe_redirect_option_validation_before_contact() {
        let fixture =
            ChainFixture::new(|_, _| "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".into());
        for value in [Value::Int(0), Value::Int(11), Value::String("5".into())] {
            let mut opts = fixture.options();
            opts.insert("max_redirects".into(), value);
            assert!(http_fetch(&opts).is_err());
        }
        for value in [Value::Int(-1), Value::String("1".into())] {
            let mut opts = fixture.options();
            opts.insert("timeout".into(), value);
            assert!(http_fetch(&opts).is_err());
        }
        // Instant's representable range differs across platforms. Windows can
        // represent this duration; Linux cannot. Test the checked-add contract,
        // not a platform-specific assumption, without sending a huge-timeout request.
        let mut huge_timeout = fixture.options();
        huge_timeout.insert("timeout".into(), Value::Int(i64::MAX));
        if Instant::now()
            .checked_add(Duration::from_secs(i64::MAX as u64))
            .is_none()
        {
            assert!(http_fetch(&huge_timeout).is_err());
        } else {
            assert!(RedirectPolicy::parse(&huge_timeout)
                .unwrap()
                .deadline
                .is_some());
        }
        let mut opts = fixture.options();
        opts.insert("timeout".into(), Value::Int(0));
        assert!(result_error(http_fetch(&opts).unwrap()).contains("timeout"));
        opts.remove("timeout");
        opts.insert(
            "headers".into(),
            Value::Map(HashMap::from([(
                "hOsT".into(),
                Value::String("other".into()),
            )])),
        );
        assert!(http_fetch(&opts).is_err());
        opts.remove("headers");
        opts.insert(
            "ignored".into(),
            Value::array(vec![Value::Secret(
                crate::interpreter::SecretValue::new("TEST", "canary").unwrap(),
            )]),
        );
        assert!(http_fetch_with_app_env(&opts, None).is_err());
        assert_eq!(fixture.finish().len(), 0);
    }

    #[test]
    fn safe_redirect_method_body_matrix() {
        for status in [301, 302, 303, 307, 308] {
            for method in ["GET", "POST", "PUT", "HEAD"] {
                let fixture = ChainFixture::new(move |n, _| {
                    if n == 0 {
                        redirect_response(status, "/final")
                    } else {
                        "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
                    }
                });
                let mut opts = fixture.options();
                opts.insert("method".into(), Value::String(method.into()));
                if method != "HEAD" {
                    opts.insert("body".into(), Value::String("payload".into()));
                    // All body sources coexist; GET conversion must remove even
                    // the sources shadowed by the final form serialization.
                    opts.insert(
                        "json".into(),
                        Value::Map(HashMap::from([(
                            "json".into(),
                            Value::String("payload".into()),
                        )])),
                    );
                    opts.insert(
                        "form".into(),
                        Value::Map(HashMap::from([(
                            "form".into(),
                            Value::String("payload".into()),
                        )])),
                    );
                    opts.insert(
                        "headers".into(),
                        Value::Map(HashMap::from([
                            ("Content-Type".into(), Value::String("text/plain".into())),
                            ("Content-Encoding".into(), Value::String("identity".into())),
                        ])),
                    );
                }
                let result = http_fetch(&opts);
                let requests = fixture.finish();
                assert_eq!(response_status(result.unwrap()), 200);
                let converts = method != "HEAD"
                    && method != "GET"
                    && (status == 303 || (method == "POST" && matches!(status, 301 | 302)));
                assert!(
                    requests[1].starts_with(&format!(
                        "{} /final ",
                        if converts { "GET" } else { method }
                    )),
                    "status={status} method={method}: {}",
                    requests[1]
                );
                if converts {
                    assert!(!requests[1].contains("payload"));
                    assert!(!requests[1].to_lowercase().contains("content-"));
                } else if method != "HEAD" {
                    assert!(requests[1].ends_with("payload"));
                }
            }
        }
    }

    #[test]
    fn safe_redirect_cross_origin_strips_permanently() {
        let return_url = Arc::new(Mutex::new(String::new()));
        let back = return_url.clone();
        let destination =
            ChainFixture::new(move |_, _| redirect_response(302, &back.lock().unwrap()));
        let target = destination.url.clone();
        let source = ChainFixture::new(move |n, _| {
            if n < 2 {
                redirect_response(302, if n == 0 { "/same" } else { &target })
            } else {
                "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
            }
        });
        *return_url.lock().unwrap() = source.url.replace("/start", "/returned");
        let mut opts = source.options();
        opts.insert(
            "auth".into(),
            Value::Map(HashMap::from([
                ("user".into(), Value::String("alice".into())),
                ("pass".into(), Value::String("password".into())),
            ])),
        );
        opts.insert(
            "cookies".into(),
            Value::Map(HashMap::from([(
                "session".into(),
                Value::String("cookie-canary".into()),
            )])),
        );
        opts.insert(
            "headers".into(),
            Value::Map(HashMap::from([
                ("X-Custom".into(), Value::String("custom-canary".into())),
                ("aCcEpT".into(), Value::String("text/plain".into())),
            ])),
        );
        let result = http_fetch(&opts);
        let source_requests = source.finish();
        let target_requests = destination.finish();
        assert_eq!(response_status(result.unwrap()), 200);
        assert_eq!(source_requests.len(), 3);
        assert_eq!(target_requests.len(), 1);
        assert!(source_requests[1].to_lowercase().contains("authorization:"));
        assert!(source_requests[1].contains("cookie-canary"));
        for request in [&source_requests[2], &target_requests[0]] {
            assert!(!request.to_lowercase().contains("authorization:"));
            assert!(!request.contains("cookie-canary"));
            assert!(!request.contains("custom-canary"));
            assert!(request.to_lowercase().contains("accept: text/plain"));
        }
    }

    #[test]
    fn safe_redirect_cross_origin_body_denied_without_contact() {
        for status in [301, 302, 303, 307, 308] {
            let destination =
                ChainFixture::new(|_, _| "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".into());
            let target = destination.url.clone();
            let source = ChainFixture::new(move |_, _| redirect_response(status, &target));
            let mut opts = source.options();
            opts.insert("method".into(), Value::String("PUT".into()));
            opts.insert("body".into(), Value::String("private-body".into()));
            let result = http_fetch(&opts);
            assert_eq!(source.finish().len(), 1);
            let requests = destination.finish();
            if status == 303 {
                assert_eq!(response_status(result.unwrap()), 200);
                assert_eq!(requests.len(), 1);
                assert!(!requests[0].contains("private-body"));
            } else {
                assert!(result_error(result.unwrap()).contains("body"));
                assert_eq!(requests.len(), 0);
            }
        }
    }

    #[test]
    fn safe_redirect_fetch_bounds_received_and_decoded_body() {
        if run_http_environment_case("safe_redirect_fetch_bounds_received_and_decoded_body") {
            return;
        }
        std::env::set_var("NTNT_MAX_RESPONSE_SIZE", "8");
        for body in ["123456789", "ééééé"] {
            let fixture = ChainFixture::new(move |_, _| {
                format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{body}\r\n0\r\n\r\n", body.len())
            });
            let result = http_fetch(&fixture.options());
            assert_eq!(fixture.finish().len(), 1);
            assert!(result_error(result.unwrap()).contains("large"));
        }
        // Three invalid bytes expand to nine UTF-8 replacement bytes: received
        // bytes fit, but the decoded result must be rejected before allocation.
        let mut response =
            b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\n".to_vec();
        response.extend_from_slice(&[0xff, 0xff, 0xff]);
        let (url, server) = raw_response_fixture(response);
        let result = http_fetch(&HashMap::from([
            ("url".into(), Value::String(url)),
            ("follow_redirects".into(), Value::Bool(true)),
        ]));
        server.join().unwrap();
        assert!(result_error(result.unwrap()).contains("Decoded response body too large"));
        std::env::remove_var("NTNT_MAX_RESPONSE_SIZE");
    }

    #[test]
    fn safe_redirect_download_follows_and_bounds_bytes() {
        if run_http_environment_case("safe_redirect_download_follows_and_bounds_bytes") {
            return;
        }
        std::env::set_var("NTNT_MAX_RESPONSE_SIZE", "8");
        let directory = download_directory("safe-download");
        std::fs::create_dir_all(&directory).unwrap();
        let destination = directory.join("file");
        for body in ["done", "123456789"] {
            std::fs::write(&destination, b"old").unwrap();
            let fixture = ChainFixture::new(move |n, _| {
                if n == 0 {
                    redirect_response(302, "/file")
                } else {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                }
            });
            let result = http_download(
                &fixture.options(),
                destination.to_str().unwrap(),
                DownloadOptions {
                    overwrite: true,
                    create_parent: false,
                },
            );
            assert_eq!(fixture.finish().len(), 2);
            if body == "done" {
                assert_eq!(response_status(result.unwrap()), 200);
                assert_eq!(std::fs::read(&destination).unwrap(), b"done");
            } else {
                assert!(result_error(result.unwrap()).contains("large"));
                assert_eq!(std::fs::read(&destination).unwrap(), b"old");
            }
            assert_no_download_temporary_file(&directory);
        }
        std::fs::remove_dir_all(directory).unwrap();
        std::env::remove_var("NTNT_MAX_RESPONSE_SIZE");
    }

    #[test]
    fn safe_redirect_cache_policy_and_hit_validation() {
        let fixture = ChainFixture::new(|_, request| {
            if request.starts_with("GET /start ") {
                redirect_response(302, "/final")
            } else {
                "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndone".into()
            }
        });
        let id = get_next_cache_id();
        CACHE_REGISTRY
            .lock()
            .unwrap()
            .insert(id, ResponseCache::new(60));
        assert_eq!(
            response_status(cache_fetch(id, &fixture.url, None).unwrap()),
            200
        );
        let mut opts = fixture.options();
        assert_eq!(
            response_status(cache_fetch(id, &fixture.url, Some(&opts)).unwrap()),
            200
        );
        opts.insert("redirect".into(), Value::String("follow".into()));
        assert_eq!(
            response_status(cache_fetch(id, &fixture.url, Some(&opts)).unwrap()),
            200
        );
        assert_eq!(
            fixture.requests.lock().unwrap().len(),
            2,
            "default and aliases share cache identity"
        );
        opts.insert("redirect".into(), Value::String("manual".into()));
        assert!(
            cache_fetch(id, &fixture.url, Some(&opts)).is_err(),
            "hot cache must validate conflicts"
        );
        opts.insert("follow_redirects".into(), Value::Bool(false));
        assert_eq!(
            response_status(cache_fetch(id, &fixture.url, Some(&opts)).unwrap()),
            302
        );
        opts.remove("redirect");
        assert_eq!(
            response_status(cache_fetch(id, &fixture.url, Some(&opts)).unwrap()),
            302
        );
        assert_eq!(fixture.requests.lock().unwrap().len(), 3);
        opts.remove("follow_redirects");
        opts.insert("redirect".into(), Value::String("error".into()));
        assert!(
            result_error(cache_fetch(id, &fixture.url, Some(&opts)).unwrap()).contains("redirect")
        );
        assert_eq!(fixture.requests.lock().unwrap().len(), 4);
        opts.insert("redirect".into(), Value::String("follow".into()));
        opts.insert("max_redirects".into(), Value::Int(1));
        assert_eq!(
            response_status(cache_fetch(id, &fixture.url, Some(&opts)).unwrap()),
            200
        );
        assert_eq!(
            fixture.requests.lock().unwrap().len(),
            6,
            "hop limit changes cache identity"
        );
        for (key, value) in [
            ("redirect", Value::String("bad".into())),
            ("timeout", Value::Int(-1)),
            ("max_redirects", Value::Int(0)),
        ] {
            let mut invalid = fixture.options();
            invalid.insert(key.into(), value);
            assert!(cache_fetch(id, &fixture.url, Some(&invalid)).is_err());
        }
        opts.insert("timeout".into(), Value::Int(0));
        assert!(
            result_error(cache_fetch(id, &fixture.url, Some(&opts)).unwrap()).contains("timeout")
        );
        opts.remove("timeout");
        opts.insert(
            "body".into(),
            Value::Secret(crate::interpreter::SecretValue::new("TEST", "cache-canary").unwrap()),
        );
        assert!(cache_fetch(id, &fixture.url, Some(&opts)).is_err());
        cache_delete(id, &fixture.url);
        assert!(CACHE_REGISTRY
            .lock()
            .unwrap()
            .get(&id)
            .unwrap()
            .entries
            .is_empty());
        CACHE_REGISTRY.lock().unwrap().remove(&id);
        assert_eq!(fixture.finish().len(), 6);
    }

    #[test]
    fn safe_redirect_download_commit_cleanup_failure_is_success() {
        let directory = download_directory("commit-warning");
        std::fs::create_dir_all(&directory).unwrap();
        let temp = directory.join("temporary");
        let dest = directory.join("destination");
        std::fs::write(&temp, b"committed").unwrap();
        let policy = RedirectPolicy::parse(&HashMap::from([(
            "follow_redirects".into(),
            Value::Bool(true),
        )]))
        .unwrap();
        let result = commit_redirect_download(policy, &temp, &dest, false, |_| {
            Err(std::io::Error::other("injected cleanup failure"))
        });
        assert_eq!(std::fs::read(&dest).unwrap(), b"committed");
        assert!(result
            .unwrap()
            .expect("successful link is committed")
            .unwrap()
            .contains("cleanup"));
        assert!(temp.exists());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn safe_redirect_download_precommit_expiry_and_cancellation() {
        let directory = download_directory("precommit");
        std::fs::create_dir_all(&directory).unwrap();
        let temp = directory.join("temporary");
        let dest = directory.join("destination");
        std::fs::write(&temp, b"new").unwrap();
        std::fs::write(&dest, b"old").unwrap();
        let policy = RedirectPolicy {
            mode: RedirectMode::Follow,
            limit: 5,
            deadline: Some(Instant::now()),
        };
        assert!(
            commit_redirect_download(policy, &temp, &dest, true, |_| panic!("not committed"))
                .unwrap()
                .unwrap_err()
                .contains("timeout")
        );
        let token = Arc::new(crate::stdlib::concurrent::CancelToken::new());
        token.cancel();
        crate::stdlib::concurrent::CURRENT_CANCEL_TOKEN
            .with(|current| *current.borrow_mut() = Some(token));
        let result =
            commit_redirect_download(policy, &temp, &dest, true, |_| panic!("not committed"));
        crate::stdlib::concurrent::CURRENT_CANCEL_TOKEN
            .with(|current| *current.borrow_mut() = None);
        assert!(result.unwrap_err().to_string().contains("cancelled"));
        assert_eq!(std::fs::read(&dest).unwrap(), b"old");
        assert_eq!(std::fs::read(&temp).unwrap(), b"new");
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn safe_redirect_empty_userinfo_denied() {
        let destination =
            ChainFixture::new(|_, _| "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".into());
        let target = destination.url.replace("http://", "http://@");
        let source = ChainFixture::new(move |_, _| redirect_response(302, &target));
        let result = http_fetch(&source.options());
        assert_eq!(source.finish().len(), 1);
        let contacts = destination.finish();
        assert!(result_error(result.unwrap()).contains("userinfo"));
        assert!(contacts.is_empty());
    }

    #[test]
    fn public_fetch_forms_reject_cancellation_before_response_headers() {
        let module = init();
        let Value::NativeFunction { func, .. } = &module["fetch"] else {
            panic!("native fetch");
        };
        for form in 0..3 {
            let token = Arc::new(crate::stdlib::concurrent::CancelToken::new());
            let server_token = Arc::clone(&token);
            let fixture = ChainFixture::new(move |_, _| {
                server_token.cancel();
                "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndone".into()
            });
            let opts = Value::Map(HashMap::from([(
                "url".into(),
                Value::String(fixture.url.clone()),
            )]));
            let args = match form {
                0 => vec![opts],
                1 => vec![Value::String(fixture.url.clone()), opts],
                _ => vec![Value::String(fixture.url.clone())],
            };
            crate::stdlib::concurrent::CURRENT_CANCEL_TOKEN.with(|current| {
                *current.borrow_mut() = Some(token);
            });
            let result = func(&args);
            crate::stdlib::concurrent::CURRENT_CANCEL_TOKEN.with(|current| {
                *current.borrow_mut() = None;
            });
            assert_eq!(fixture.finish().len(), 1);
            assert!(
                result
                    .expect_err("cancelled fetch must not succeed")
                    .to_string()
                    .contains("Task cancelled"),
                "form {form}"
            );
        }
    }

    #[test]
    fn safe_redirect_public_dispatch_variants() {
        let fixture = ChainFixture::new(|_, request| {
            if request.starts_with("GET /start ") {
                redirect_response(302, "/final")
            } else {
                "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndone".into()
            }
        });
        let default_options =
            || HashMap::from([("url".into(), Value::String(fixture.url.clone()))]);
        let module = init();
        let call = |name: &str, args: &[Value]| {
            let Value::NativeFunction { func, .. } = &module[name] else {
                panic!("native function");
            };
            func(args).unwrap()
        };
        assert_eq!(
            response_status(call("fetch", &[Value::Map(default_options())])),
            200
        );
        assert_eq!(
            response_status(call(
                "fetch",
                &[
                    Value::String(fixture.url.clone()),
                    Value::Map(default_options())
                ]
            )),
            200
        );
        let cache = call("Cache", &[Value::Int(60)]);
        assert_eq!(
            response_status(call("cache_fetch", &[cache, Value::Map(default_options())])),
            200
        );
        let directory = download_directory("public-dispatch");
        let path = directory.join("file");
        let options = Value::Map(HashMap::from([("create_parent".into(), Value::Bool(true))]));
        assert_eq!(
            response_status(call(
                "download",
                &[
                    Value::Map(default_options()),
                    Value::String(path.display().to_string()),
                    options
                ]
            )),
            200
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"done");
        assert_eq!(
            response_status(call(
                "download",
                &[
                    Value::String(fixture.url.clone()),
                    Value::String(path.display().to_string())
                ]
            )),
            200
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"done");
        std::fs::remove_dir_all(directory).unwrap();
        let mut opts = fixture.options();
        opts.insert("follow_redirects".into(), Value::Bool(false));
        assert_eq!(response_status(call("fetch", &[Value::Map(opts)])), 302);
        assert_eq!(fixture.finish().len(), 11);
    }

    #[test]
    fn safe_redirect_protected_proxy_bypass_and_blocked_hop() {
        if run_http_environment_case("safe_redirect_protected_proxy_bypass_and_blocked_hop") {
            return;
        }
        std::env::set_var("NTNT_BLOCKED_HOSTS", "localhost");
        let proxy = ChainFixture::new(|_, _| panic!("protected request reached proxy"));
        std::env::set_var("HTTP_PROXY", &proxy.url);
        std::env::set_var("http_proxy", &proxy.url);
        std::env::set_var("ALL_PROXY", &proxy.url);
        std::env::set_var("NO_PROXY", "");
        std::env::set_var("no_proxy", "");
        let destination =
            ChainFixture::new(|_, _| "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".into());
        let target = destination.url.replace("127.0.0.1", "localhost");
        let source = ChainFixture::new(move |_, _| redirect_response(302, &target));
        let result = http_fetch(&source.options());
        assert_eq!(source.finish().len(), 1);
        assert!(destination.finish().is_empty());
        assert!(proxy.finish().is_empty());
        assert!(result_error(result.unwrap()).contains("blocked"));
    }

    #[test]
    fn safe_redirect_resolution_set_is_all_validated() {
        let config = SsrfConfig {
            oauth_loopback_http: false,
            enabled: true,
            allow_localhost: false,
            localhost_follows_mode: false,
            allow_private: false,
            blocked_hosts: Vec::new(),
        };
        let public = "8.8.8.8:443".parse().unwrap();
        let blocked = "127.0.0.1:443".parse().unwrap();
        assert!(validate_resolved_addresses(
            &config,
            false,
            "example.test".into(),
            vec![public, blocked]
        )
        .is_err());
        assert!(
            validate_resolved_addresses(&config, false, "example.test".into(), vec![]).is_err()
        );
        let approved = vec![public, "1.1.1.1:443".parse().unwrap()];
        let target =
            validate_resolved_addresses(&config, false, "example.test".into(), approved.clone())
                .unwrap();
        assert_eq!(target.addresses, approved);
        assert_eq!(target.host, "example.test");
    }

    fn ssrf_config_from(vars: &[(&str, &str)]) -> SsrfConfig {
        let vars: HashMap<String, String> = vars
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect();
        SsrfConfig::from_environment(|key| vars.get(key).cloned())
    }

    #[test]
    fn ssrf_mode_selected_after_startup_only_tightens_loopback() {
        // Development host: an application-selected production mode still blocks loopback.
        let development = ssrf_config_from(&[]);
        assert!(development.enabled);
        assert!(development.allows_localhost(false));
        assert!(!development.allows_localhost(true));
        // Production host: an application-selected development mode cannot reopen loopback.
        let production = ssrf_config_from(&[("NTNT_ENV", "production")]);
        assert!(!production.allows_localhost(false));
        assert!(!production.allows_localhost(true));
        // An explicit host decision wins over every mode, as before.
        let allowed = ssrf_config_from(&[("NTNT_ENV", "prod"), ("NTNT_ALLOW_LOCALHOST", "true")]);
        assert!(allowed.allows_localhost(true));
        let denied = ssrf_config_from(&[("NTNT_ALLOW_LOCALHOST", "false")]);
        assert!(!denied.allows_localhost(false));

        let loopback = vec!["127.0.0.1:80".parse().unwrap()];
        assert!(validate_resolved_addresses(
            &development,
            false,
            "a.test".into(),
            loopback.clone()
        )
        .is_ok());
        let error = validate_resolved_addresses(&development, true, "a.test".into(), loopback)
            .expect_err("production selected by the application blocks loopback");
        assert!(error.contains("Localhost requests blocked"), "{error}");
    }

    #[test]
    fn ssrf_policy_is_captured_once() {
        struct Restore(Option<std::ffi::OsString>);
        impl Drop for Restore {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(value) => std::env::set_var("NTNT_SSRF_PROTECTION", value),
                    None => std::env::remove_var("NTNT_SSRF_PROTECTION"),
                }
            }
        }
        let captured = get_ssrf_config().enabled;
        let _restore = Restore(std::env::var_os("NTNT_SSRF_PROTECTION"));
        std::env::set_var(
            "NTNT_SSRF_PROTECTION",
            if captured { "false" } else { "true" },
        );
        assert_ne!(
            SsrfConfig::from_environment(|key| std::env::var(key).ok()).enabled,
            captured
        );
        assert_eq!(get_ssrf_config().enabled, captured);
        // Requests consult the captured policy: an enabled policy rejects the
        // scheme before any resolution; a disabled one admits the URL untouched.
        assert_eq!(
            validated_http_target("ftp://policy.invalid/").is_err(),
            captured
        );
    }

    #[test]
    fn interpreter_construction_captures_ssrf_policy() {
        // Process-per-test runners start with no snapshot, so this observes the
        // capture that Interpreter::new() performs before any source is evaluated.
        let _interpreter = crate::interpreter::Interpreter::new();
        assert!(SSRF_CONFIG.get().is_some());
    }

    /// Loopback and private targets allowed, so only metadata and blocked-host
    /// rules can deny a request.
    fn permissive_ssrf_config(blocked_hosts: &str) -> SsrfConfig {
        ssrf_config_from(&[
            ("NTNT_ALLOW_LOCALHOST", "true"),
            ("NTNT_ALLOW_PRIVATE_IPS", "true"),
            ("NTNT_BLOCKED_HOSTS", blocked_hosts),
        ])
    }

    /// Validates `url` against a synthetic DNS answer (never the network) and
    /// reports how many lookups were made.
    fn target_with_dns(
        config: &SsrfConfig,
        url: &str,
        answer: &[&str],
    ) -> (
        std::result::Result<Option<ValidatedHttpTarget>, String>,
        usize,
    ) {
        let answer: Vec<SocketAddr> = answer.iter().map(|a| a.parse().unwrap()).collect();
        let lookups = std::cell::Cell::new(0);
        let resolve = |_: &str, _: u16| {
            lookups.set(lookups.get() + 1);
            Ok(answer.clone())
        };
        let result = validated_http_target_with(config, false, url, &resolve);
        (result, lookups.get())
    }

    #[test]
    fn ssrf_metadata_hosts_are_denied_in_every_spelling_before_resolution() {
        let config = permissive_ssrf_config("");
        for url in [
            "http://metadata.google.internal/computeMetadata/v1/",
            "http://metadata.google.internal./computeMetadata/v1/",
            "http://METADATA.Google.Internal./computeMetadata/v1/",
            "http://metadata.goog../computeMetadata/v1/",
            "http://169.254.169.254./latest/meta-data/",
            "http://0xA9FEA9FE/latest/meta-data/",
            "http://[FD00:EC2:0:0:0:0:0:254]/latest/meta-data/",
            "http://[fd00:ec2::254]/latest/meta-data/",
            "http://[::ffff:169.254.169.254]/latest/meta-data/",
            "http://[::ffff:a9fe:aa02]/v2/credentials",
            "http://[::169.254.169.254]/latest/meta-data/",
        ] {
            // The answer is public, so only the host check can deny the request.
            let (result, lookups) = target_with_dns(&config, url, &["93.184.216.34:80"]);
            let error = result.expect_err(url);
            assert!(
                error.contains("Cloud metadata endpoint blocked"),
                "{url}: {error}"
            );
            assert_eq!(lookups, 0, "{url} was resolved before the metadata denial");
        }
    }

    #[test]
    fn ssrf_blocked_hosts_compare_canonical_names_and_addresses() {
        let config = permissive_ssrf_config(" Internal.Example. , [2001:DB8:0::7], 10.0.0.9,,");
        assert_eq!(
            config.blocked_hosts,
            vec![
                CanonicalHost::Name("internal.example".into()),
                CanonicalHost::Ip("2001:db8::7".parse().unwrap()),
                CanonicalHost::Ip("10.0.0.9".parse().unwrap()),
            ]
        );
        for url in [
            "http://internal.example/",
            "http://internal.example./",
            "http://INTERNAL.example../",
            "http://api.internal.example./v1",
            "http://[2001:db8:0:0:0:0:0:7]/",
            "http://[::ffff:10.0.0.9]/",
            "http://10.0.0.9./",
        ] {
            let (result, lookups) = target_with_dns(&config, url, &["93.184.216.34:80"]);
            let error = result.expect_err(url);
            assert!(error.contains("is blocked"), "{url}: {error}");
            assert_eq!(
                lookups, 0,
                "{url} was resolved before the blocked-host denial"
            );
        }
        // A DNS name that resolves to a blocked address is blocked as well.
        for answer in ["10.0.0.9:80", "[::ffff:10.0.0.9]:80", "[2001:db8::7]:80"] {
            let (result, lookups) = target_with_dns(&config, "http://alias.test/", &[answer]);
            let error = result.expect_err(answer);
            assert!(error.contains("is blocked"), "{answer}: {error}");
            assert_eq!(lookups, 1);
        }
        // Suffix matching still requires a whole label.
        let (result, _) = target_with_dns(
            &config,
            "http://notinternal.example/",
            &["93.184.216.34:80"],
        );
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn ssrf_resolved_metadata_addresses_are_denied_despite_network_allowances() {
        let config = permissive_ssrf_config("");
        let public: SocketAddr = "93.184.216.34:80".parse().unwrap();
        for resolved in [
            "169.254.169.254:80",
            "169.254.170.2:80",
            "[fd00:ec2::254]:80",
            "[::ffff:169.254.169.254]:80",
            "[::ffff:169.254.170.2]:80",
            "[::169.254.169.254]:80",
            "[::169.254.170.2]:80",
        ] {
            let address: SocketAddr = resolved.parse().unwrap();
            // Every address in the answer is checked, wherever it appears.
            for answer in [vec![address], vec![public, address]] {
                let error = validate_resolved_addresses(&config, false, "a.test".into(), answer)
                    .expect_err(resolved);
                assert!(
                    error.contains("Cloud metadata endpoint blocked"),
                    "{resolved}: {error}"
                );
            }
        }
        // The private-network and loopback allowances still admit other targets.
        for resolved in [
            "10.0.0.5:80",
            "169.254.1.1:80",
            "[fd00:ec2::253]:80",
            "[::ffff:10.0.0.5]:80",
            "127.0.0.1:80",
        ] {
            let answer = vec![resolved.parse().unwrap()];
            assert!(
                validate_resolved_addresses(&config, false, "a.test".into(), answer).is_ok(),
                "{resolved}"
            );
        }
    }

    #[test]
    fn ssrf_ranges_apply_to_every_spelling_of_an_address() {
        let check = |config: &SsrfConfig, address: &str| {
            let answer = vec![format!("{address}:80").parse().unwrap()];
            validate_resolved_addresses(config, false, "a.test".into(), answer).map(|_| ())
        };
        let default = ssrf_config_from(&[("NTNT_ENV", "production")]);
        let private = ssrf_config_from(&[
            ("NTNT_ENV", "production"),
            ("NTNT_ALLOW_PRIVATE_IPS", "true"),
        ]);
        // Private networks, Tailscale's range included, need the setting.
        for address in [
            "10.0.0.5",
            "100.64.0.1",
            "100.100.100.100",
            "[::ffff:100.64.0.1]",
            "[::10.0.0.5]",
            "[64:ff9b::a00:5]",
            "[2002:a00:5::1]",
            "[fd7a:115c:a1e0::1]",
            "240.0.0.1",
        ] {
            let error = check(&default, address).expect_err(address);
            assert!(error.contains("Private IP address blocked"), "{error}");
            assert_eq!(check(&private, address), Ok(()), "{address}");
        }
        // Allowing private networks doesn't allow this machine.
        for address in [
            "127.0.0.1",
            "0.0.0.0",
            "[::]",
            "[::1]",
            "[::ffff:127.0.0.1]",
            "[::ffff:0.0.0.0]",
            "[::127.0.0.1]",
            "[64:ff9b::7f00:1]",
        ] {
            for config in [&default, &private] {
                let error = check(config, address).expect_err(address);
                assert!(error.contains("Localhost requests blocked"), "{error}");
            }
        }
        // A public host stays reachable, also where only NAT64 leads to it.
        for address in ["100.63.0.1", "100.128.0.1", "[64:ff9b::808:808]"] {
            assert_eq!(check(&default, address), Ok(()), "{address}");
        }
        let error = check(&permissive_ssrf_config(""), "[64:ff9b::a9fe:a9fe]").unwrap_err();
        assert!(error.contains("Cloud metadata endpoint blocked"), "{error}");
    }

    #[test]
    fn ssrf_dns_alias_to_metadata_is_denied_after_resolution() {
        let config = permissive_ssrf_config("");
        for answer in [
            "169.254.169.254:80",
            "[::ffff:169.254.169.254]:80",
            "[fd00:ec2::254]:80",
        ] {
            let (result, lookups) = target_with_dns(
                &config,
                "http://rebinding.example/latest/meta-data/",
                &[answer],
            );
            let error = result.expect_err(answer);
            assert!(
                error.contains("Cloud metadata endpoint blocked"),
                "{answer}: {error}"
            );
            assert_eq!(lookups, 1);
        }
    }

    #[test]
    fn ssrf_redirect_hop_to_metadata_is_denied() {
        if run_http_environment_case("ssrf_redirect_hop_to_metadata_is_denied") {
            return;
        }
        // The first hop is a permitted loopback fixture; the redirect target is
        // the IPv4-mapped spelling of the metadata address.
        let source = ChainFixture::new(|_, _| {
            redirect_response(302, "http://[::ffff:169.254.169.254]/latest/meta-data/")
        });
        let result = http_fetch(&source.options());
        assert_eq!(source.finish().len(), 1);
        let error = result_error(result.unwrap());
        assert!(error.contains("Cloud metadata endpoint blocked"), "{error}");
    }

    #[test]
    fn validated_target_is_contacted_without_resolving_the_name_again() {
        // `.invalid` never resolves (RFC 6761). Reaching the fixture through that
        // name proves the client connects to the validated address set instead of
        // resolving the name again at connection time, where DNS could rebind it.
        let fixture = ChainFixture::new(|_, _| {
            "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\npinned".into()
        });
        let address: SocketAddr = fixture
            .url
            .trim_start_matches("http://")
            .trim_end_matches("/start")
            .parse()
            .unwrap();
        let url = format!("http://rebind.invalid:{}/start", address.port());
        let lookups = std::cell::Cell::new(0);
        let resolve = |host: &str, port: u16| {
            lookups.set(lookups.get() + 1);
            assert_eq!((host, port), ("rebind.invalid", address.port()));
            Ok(vec![address])
        };
        let target = validated_http_target_with(&permissive_ssrf_config(""), false, &url, &resolve)
            .unwrap()
            .expect("protected target");
        let client = build_http_client_for_target(false, false, Some(target)).unwrap();
        let body = client.get(&url).send().unwrap().text().unwrap();
        assert_eq!(body, "pinned");
        assert_eq!(lookups.get(), 1);
        let requests = fixture.finish();
        assert_eq!(requests.len(), 1);
        assert!(
            requests[0]
                .to_ascii_lowercase()
                .contains(&format!("host: rebind.invalid:{}", address.port())),
            "{}",
            requests[0]
        );
    }

    #[test]
    fn safe_redirect_whole_chain_timeout() {
        for final_ms in [799, 800] {
            let now = Arc::new(Mutex::new(Instant::now()));
            let server = now.clone();
            let source = ChainFixture::new(move |hop, _| {
                if hop == 0 {
                    *server.lock().unwrap() += Duration::from_millis(1_200);
                    redirect_response(302, "/final")
                } else {
                    *server.lock().unwrap() += Duration::from_millis(final_ms);
                    "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
                }
            });
            let mut opts = source.options();
            opts.insert("timeout".into(), Value::Int(2));
            let result = with_clock(
                now,
                &[Duration::from_secs(2), Duration::from_millis(800)],
                || http_fetch(&opts),
            )
            .unwrap();
            let requests = source.finish();
            assert_eq!(requests.len(), 2);
            assert!(requests[1].starts_with("GET /final "));
            if final_ms == 799 {
                assert_eq!(response_status(result), 200);
            } else {
                assert_eq!(result_error(result), "HTTP chain timeout");
            }
        }
    }

    #[test]
    fn safe_redirect_relative_success() {
        let source = ChainFixture::new(|n, _| {
            if n == 0 {
                redirect_response(302, "/final")
            } else {
                "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndone".into()
            }
        });
        let result = http_fetch(&source.options());
        let map = result_map(result.expect("safe opt-in should be accepted"));
        assert!(matches!(map.get("status"), Some(Value::Int(200))));
        assert!(matches!(map.get("redirected"), Some(Value::Bool(true))));
        assert!(matches!(map.get("body"), Some(Value::String(s)) if s == "done"));
        assert!(
            matches!(map.get("url"), Some(Value::String(s)) if s == &source.url.replace("/start", "/final"))
        );
        let requests = source.finish();
        assert_eq!(requests.len(), 2);
        assert!(requests[1].starts_with("GET /final "));
    }

    #[test]
    fn secret_bearing_fetch_never_follows_redirects() {
        let fixture = redirect_fixture(307);
        let result = http_fetch_with_app_env(
            &HashMap::from([
                ("url".to_string(), Value::String(fixture.url.clone())),
                ("method".to_string(), Value::String("POST".to_string())),
                ("follow_redirects".to_string(), Value::Bool(false)),
                (
                    "body".to_string(),
                    Value::Secret(
                        crate::interpreter::SecretValue::new(
                            "REDIRECT_SECRET",
                            "secret-body-canary",
                        )
                        .expect("valid secret"),
                    ),
                ),
            ]),
            Some("development"),
        )
        .expect("fetch should return a Result value");

        assert_eq!(response_status(result), 307);
        assert_eq!(fixture.finish(), 0, "secret request must not follow");
    }

    #[test]
    fn fetch_rejects_non_boolean_redirect_policy() {
        let error = http_fetch(&HashMap::from([
            (
                "url".to_string(),
                Value::String("http://127.0.0.1:1/not-requested".to_string()),
            ),
            (
                "follow_redirects".to_string(),
                Value::String("yes".to_string()),
            ),
        ]))
        .expect_err("redirect policy must be typed");

        assert!(error
            .to_string()
            .contains("follow_redirects must be a Bool"));
    }

    #[test]
    fn download_does_not_follow_redirects_or_create_a_file() {
        for status in [301, 302, 303, 307, 308] {
            let fixture = redirect_fixture(status);
            let path = std::env::temp_dir().join(format!(
                "ntnt-redirect-download-{}-{status}",
                std::process::id()
            ));
            let _ = std::fs::remove_file(&path);
            let result = http_download(
                &HashMap::from([
                    ("url".to_string(), Value::String(fixture.url.clone())),
                    ("redirect".into(), Value::String("manual".into())),
                ]),
                path.to_str().expect("UTF-8 temp path"),
                DownloadOptions {
                    overwrite: true,
                    create_parent: true,
                },
            )
            .expect("download should return a Result value");

            assert!(
                matches!(result, Value::EnumValue { ref variant, .. } if variant == "Err"),
                "download must return the {status} response as an error"
            );
            assert!(
                !path.exists(),
                "download must not create a file for {status}"
            );
            assert_eq!(fixture.finish(), 0, "must not follow {status} redirect");
        }
    }

    #[test]
    fn download_posts_request_options_and_streams_binary_bytes() {
        let expected = vec![b'R', b'I', b'F', b'F', 0, 255, 128, b'W', b'A', b'V', b'E'];
        let expected_body = "{\"cfg_scale\":4,\"input\":\"Hello\"}";
        let (written, consumed) = mpsc::channel();
        let (url, server) = binary_post_fixture(expected_body, expected.clone(), consumed);
        let directory = std::env::temp_dir().join(format!(
            "ntnt-binary-download-{}-{}",
            std::process::id(),
            DOWNLOAD_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let destination = directory.join("take.wav");
        let request = HashMap::from([
            ("url".to_string(), Value::String(url)),
            ("method".to_string(), Value::String("POST".to_string())),
            (
                "headers".to_string(),
                Value::Map(HashMap::from([(
                    "x-studio".to_string(),
                    Value::String("sound-stage".to_string()),
                )])),
            ),
            (
                "json".to_string(),
                Value::Map(HashMap::from([
                    ("input".to_string(), Value::String("Hello".to_string())),
                    ("cfg_scale".to_string(), Value::Int(4)),
                ])),
            ),
        ]);

        let split = expected.len() / 2;
        let result = with_clock(
            Arc::new(Mutex::new(Instant::now())),
            &[Duration::from_secs(30)],
            || {
                ON_CHUNK.sync_scope(
                    Box::new(move |n| {
                        if n == split {
                            written.send(()).unwrap();
                        }
                    }),
                    || {
                        http_download(
                            &request,
                            destination.to_str().expect("UTF-8 destination"),
                            DownloadOptions {
                                overwrite: false,
                                create_parent: true,
                            },
                        )
                        .expect("download result")
                    },
                )
            },
        );

        server.join().expect("binary fixture");
        assert_eq!(std::fs::read(&destination).unwrap(), expected);
        let result = result_map(result);
        assert!(matches!(result.get("status"), Some(Value::Int(200))));
        assert!(matches!(result.get("size"), Some(Value::Int(11))));
        assert!(matches!(result.get("bytes_written"), Some(Value::Int(11))));
        assert_eq!(
            result["sha256"].to_string(),
            hex::encode(Sha256::digest(&expected))
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn download_non_success_preserves_destination_and_removes_temporary_file() {
        let response = b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 12\r\nConnection: close\r\n\r\ntry tomorrow".to_vec();
        let (url, server) = raw_response_fixture(response);
        let directory = download_directory("failed-download");
        let destination = directory.join("take.wav");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(&destination, b"approved take").unwrap();

        let result = http_download(
            &HashMap::from([("url".to_string(), Value::String(url))]),
            destination.to_str().unwrap(),
            DownloadOptions {
                overwrite: true,
                create_parent: false,
            },
        )
        .expect("download result");

        server.join().unwrap();
        assert_eq!(result_error(result), "HTTP error: status 503");
        assert_eq!(std::fs::read(&destination).unwrap(), b"approved take");
        assert_no_download_temporary_file(&directory);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn download_truncated_body_preserves_destination_and_removes_temporary_file() {
        let response =
            b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\npartial".to_vec();
        let (url, server) = raw_response_fixture(response);
        let directory = download_directory("truncated-download");
        let destination = directory.join("take.wav");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(&destination, b"approved take").unwrap();

        let result = http_download(
            &HashMap::from([("url".to_string(), Value::String(url))]),
            destination.to_str().unwrap(),
            DownloadOptions {
                overwrite: true,
                create_parent: false,
            },
        )
        .expect("download result");

        server.join().unwrap();
        assert!(result_error(result).contains("Failed to read response"));
        assert_eq!(std::fs::read(&destination).unwrap(), b"approved take");
        assert_no_download_temporary_file(&directory);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn legacy_download_cancelled_before_response_headers_keeps_diagnostic() {
        let directory = download_directory("cancel-before-headers");
        std::fs::create_dir_all(&directory).unwrap();
        let destination = directory.join("take.wav");
        std::fs::write(&destination, b"approved take").unwrap();
        let token = Arc::new(crate::stdlib::concurrent::CancelToken::new());
        let server_token = Arc::clone(&token);
        let fixture = ChainFixture::new(move |_, _| {
            // Request preparation/send has completed, but response processing
            // has not. This deterministically exercises the hosted-CI race.
            server_token.cancel();
            "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
        });
        crate::stdlib::concurrent::CURRENT_CANCEL_TOKEN.with(|current| {
            *current.borrow_mut() = Some(token);
        });
        let result = http_download(
            &HashMap::from([
                ("url".into(), Value::String(fixture.url.clone())),
                ("redirect".into(), Value::String("manual".into())),
            ]),
            destination.to_str().unwrap(),
            DownloadOptions {
                overwrite: true,
                create_parent: false,
            },
        );
        crate::stdlib::concurrent::CURRENT_CANCEL_TOKEN.with(|current| {
            *current.borrow_mut() = None;
        });
        assert_eq!(fixture.finish().len(), 1);
        assert!(result
            .expect_err("cancelled download must fail")
            .to_string()
            .contains("download cancelled"));
        assert_eq!(std::fs::read(&destination).unwrap(), b"approved take");
        assert_no_download_temporary_file(&directory);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn download_cancellation_preserves_destination_and_removes_temporary_file() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("take.wav");
        std::fs::write(&destination, b"approved take").unwrap();
        let error = cancel_after_first_chunk(|options| {
            http_download(
                options,
                destination.to_str().unwrap(),
                DownloadOptions {
                    overwrite: true,
                    create_parent: false,
                },
            )
        });
        assert!(error.to_string().contains("download cancelled"));
        assert_eq!(std::fs::read(&destination).unwrap(), b"approved take");
        assert_no_download_temporary_file(directory.path());
    }

    #[test]
    fn request_map_download_defaults_reject_overwrite_and_missing_parent() {
        let request = Value::Map(HashMap::from([(
            "url".to_string(),
            Value::String("http://127.0.0.1:1/audio".to_string()),
        )]));
        let directory = download_directory("safe-download-defaults");
        let destination = directory.join("take.wav");

        let missing_parent = download_from_args(&[
            request.clone(),
            Value::String(destination.to_string_lossy().into_owned()),
        ])
        .expect("download result");
        assert!(result_error(missing_parent).contains("parent directory does not exist"));

        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(&destination, b"approved take").unwrap();
        let existing = download_from_args(&[
            request,
            Value::String(destination.to_string_lossy().into_owned()),
        ])
        .expect("download result");
        assert!(result_error(existing).contains("destination already exists"));
        assert_eq!(std::fs::read(&destination).unwrap(), b"approved take");
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn legacy_download_creates_parent_and_overwrites_destination() {
        let expected = b"new take".to_vec();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            expected.len()
        )
        .into_bytes()
        .into_iter()
        .chain(expected.clone())
        .collect();
        let (url, server) = raw_response_fixture(response);
        let directory = download_directory("legacy-download");
        let destination = directory.join("nested/take.wav");

        let result = download_from_args(&[
            Value::String(url),
            Value::String(destination.to_string_lossy().into_owned()),
        ])
        .expect("download result");

        server.join().unwrap();
        assert_eq!(std::fs::read(&destination).unwrap(), expected);
        assert!(matches!(
            result_map(result).get("bytes_written"),
            Some(Value::Int(8))
        ));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn overwrite_preserves_existing_destination_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let expected = b"replacement".to_vec();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            expected.len()
        )
        .into_bytes()
        .into_iter()
        .chain(expected.clone())
        .collect();
        let (url, server) = raw_response_fixture(response);
        let directory = download_directory("overwrite-permissions");
        std::fs::create_dir_all(&directory).unwrap();
        let destination = directory.join("artifact");
        std::fs::write(&destination, b"original").unwrap();
        std::fs::set_permissions(&destination, std::fs::Permissions::from_mode(0o751)).unwrap();

        let result = download_from_args(&[
            Value::String(url),
            Value::String(destination.to_string_lossy().into_owned()),
        ])
        .expect("download result");

        server.join().unwrap();
        assert!(matches!(
            result_map(result).get("bytes_written"),
            Some(Value::Int(11))
        ));
        assert_eq!(std::fs::read(&destination).unwrap(), expected);
        assert_eq!(
            std::fs::metadata(&destination)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o751
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn secret_transport_requires_https_by_default() {
        let error = validate_secret_transport("http://127.0.0.1:8080/api", true, None)
            .expect_err("secret-bearing HTTP must fail closed without APP_ENV=development");
        assert!(error.to_string().contains("HTTPS"));

        assert!(validate_secret_transport("https://api.example.com/v1", true, None).is_ok());
        assert!(validate_secret_transport("http://api.example.com/v1", false, None).is_ok());
    }

    #[test]
    fn development_allows_secret_http_only_to_loopback_hosts() {
        for url in [
            "http://localhost:8080/api",
            "http://127.0.0.1:8080/api",
            "http://127.42.0.9:8080/api",
            "http://[::1]:8080/api",
        ] {
            assert!(
                validate_secret_transport(url, true, Some("development")).is_ok(),
                "development should allow loopback URL: {url}"
            );
        }

        for url in [
            "http://example.com/api",
            "http://localhost.example.com/api",
            "http://localhost./api",
            "http://10.0.0.8/api",
            "http://192.168.1.10/api",
            "http://0.0.0.0:8080/api",
            "http://[::]:8080/api",
        ] {
            assert!(
                validate_secret_transport(url, true, Some("development")).is_err(),
                "development must reject non-loopback URL: {url}"
            );
        }

        assert!(
            validate_secret_transport("http://localhost:8080/api", true, Some("production"))
                .is_err()
        );
        assert!(validate_secret_transport("http://localhost:8080/api", true, Some("dev")).is_err());
        let invalid = validate_secret_transport("not a URL", true, Some("development"))
            .expect_err("malformed secret-bearing URL must fail");
        assert!(invalid.to_string().contains("valid URL"));

        let ssrf_error = format_ssrf_error("Localhost requests blocked", true);
        assert!(ssrf_error.contains("APP_ENV=development"));
        assert!(ssrf_error.contains("SSRF policy remains independent"));
    }

    #[test]
    fn cache_fetch_rejects_secret_bearing_options_before_cache_lookup() {
        let canary = "cache-secret-canary";
        let options = HashMap::from([
            (
                "url".to_string(),
                Value::String("http://127.0.0.1:1/never-requested".to_string()),
            ),
            (
                "headers".to_string(),
                Value::Map(HashMap::from([(
                    "Authorization".to_string(),
                    Value::Secret(
                        crate::interpreter::SecretValue::new("CACHE_SECRET", canary)
                            .expect("valid secret"),
                    ),
                )])),
            ),
        ]);

        let error = cache_fetch(0, "http://127.0.0.1:1/never-requested", Some(&options))
            .expect_err("secret-bearing requests must not use the response cache");
        assert!(!error.to_string().contains(canary));
    }
}
