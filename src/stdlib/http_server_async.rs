//! Async HTTP Server module for NTNT
//!
//! High-concurrency HTTP server using Axum + Tokio for production workloads.
//!
//! ## Architecture
//!
//! The NTNT interpreter uses `Rc<RefCell<>>` for closures, which is not thread-safe.
//! This module bridges async Axum to the sync interpreter via message passing:
//!
//! 1. Async handlers receive HTTP requests
//! 2. Requests are converted to BridgeRequest and sent via channel
//! 3. Interpreter thread processes the request and sends response back
//! 4. Async handler receives BridgeResponse and converts to HTTP response
//!
//! ## Features
//!
//! - High-concurrency via Tokio async runtime
//! - Static file serving with caching headers
//! - Handler-selected file downloads with byte ranges and no compression
//! - Request timeouts
//! - Gzip compression
//! - Graceful shutdown
//!
//! ## Usage
//!
//! ```bash
//! ntnt run server.tnt
//! ```

use super::http_connections::Connections;
use super::upload_space::{CompleteBody, Refusal, UploadSpace};
use crate::error::{IntentError, Result};
use crate::interpreter::Value;
use crate::stdlib::http_bridge::{
    BodyFile, BridgeRequest, BridgeResponse, PreparedRoute, SharedHandle,
};
use axum::{
    body::Body,
    extract::{ConnectInfo, State},
    http::{header, Request, StatusCode},
    response::Response,
    Router,
};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;
use tokio::time::Instant;
use tower_http::{
    compression::{
        predicate::{DefaultPredicate, NotForContentType, Predicate},
        CompressionLayer,
    },
    cors::CorsLayer,
    timeout::TimeoutLayer,
    trace::TraceLayer,
};

use super::http_server::{
    get_default_security_headers, get_mime_type, CorsConfig, CspConfig, FileSpec, GuardedFile,
    RouteBody, StaticOptions,
};

/// Explicit CSP, like a handler header, takes precedence over listener defaults.
fn apply_csp(response: &mut Response<Body>, csp_header: Option<(&str, &str)>) {
    // Apply CSP header independently of NTNT_SECURITY_HEADERS toggle —
    // CSP is explicitly configured by the user via enable_csp(), not a default header.
    if let Some((csp_name, csp_value)) = csp_header {
        let headers = response.headers_mut();
        if let Ok(name) = header::HeaderName::try_from(csp_name) {
            if !headers.contains_key(&name) {
                if let Ok(hv) = header::HeaderValue::from_str(csp_value) {
                    headers.insert(name, hv);
                }
            }
        }
    }
}

fn apply_runtime_defaults(response: &mut Response<Body>) {
    let disabled = std::env::var("NTNT_SECURITY_HEADERS")
        .map(|v| v == "0" || v.to_lowercase() == "false")
        .unwrap_or(false);

    if !disabled {
        let security_headers = get_default_security_headers();
        let headers = response.headers_mut();
        for (key, value) in security_headers {
            if let Ok(name) = header::HeaderName::try_from(key.as_str()) {
                if !headers.contains_key(&name) {
                    if let Value::String(val) = value {
                        if let Ok(hv) = header::HeaderValue::from_str(&val) {
                            headers.insert(name, hv);
                        }
                    }
                }
            }
        }
    }

    // Cache-Control for dynamic responses (independent of security headers toggle)
    // File responses set their own Cache-Control in serve_file().
    let headers = response.headers_mut();
    if !headers.contains_key(header::CACHE_CONTROL) {
        headers.insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-store"),
        );
    }
}

/// Route segment for pattern matching (mirrors sync version)
#[derive(Debug, Clone)]
pub enum RouteSegment {
    Static(String),
    Param(String),
}

/// Compiled route with parsed pattern
#[derive(Debug, Clone)]
pub struct Route {
    pub method: String,
    pub pattern: String,
    pub segments: Vec<RouteSegment>,
}

/// Route registration - stores pattern info only (not Values)
#[derive(Debug, Clone)]
pub struct RouteInfo {
    pub route: Route,
    pub handler_name: String,
    /// Per-route rate override (#294).
    pub rate: Option<crate::stdlib::rate_limit::RouteRate>,
    pub body: RouteBody,
    /// "METHOD /pattern", built once at registration.
    pub route_id: Arc<str>,
}

impl RouteInfo {
    fn new(
        method: &str,
        pattern: &str,
        handler_name: &str,
        rate: Option<crate::stdlib::rate_limit::RouteRate>,
        body: RouteBody,
    ) -> Self {
        Self {
            route: Route {
                method: method.to_owned(),
                pattern: pattern.to_owned(),
                segments: parse_route_pattern(pattern),
            },
            handler_name: handler_name.to_owned(),
            rate,
            body,
            route_id: Arc::from(format!("{method} {pattern}")),
        }
    }
}

/// A matched dynamic route.
#[derive(Debug, Clone)]
pub struct RouteMatch {
    pub handler_name: String,
    pub params: HashMap<String, String>,
    /// "METHOD /pattern": the per-route limiter key (shared, not copied).
    pub route_id: Arc<str>,
    pub rate: Option<crate::stdlib::rate_limit::RouteRate>,
    pub body: RouteBody,
}

/// Static directory configuration
#[derive(Debug, Clone)]
pub struct StaticDir {
    pub url_prefix: String,
    pub fs_path: String,
    pub options: StaticOptions,
}

/// What a request path means to one static directory.
enum StaticLookup {
    File(String),
    /// Nothing by that name. A later directory may have it.
    Missing,
    /// Not servable. No later directory is tried for a public file.
    Refused,
}

/// A request path inside a static directory.
struct StaticMatch {
    file: Option<String>,
    middleware: bool,
    /// The code generation that registered the directory.
    generation: u64,
}

impl StaticDir {
    /// The part of a request path inside this directory.
    fn relative<'a>(&self, path: &'a str) -> Option<&'a str> {
        let relative = path.strip_prefix(&self.url_prefix)?;
        // Match a whole mount path, not a sibling such as /assets-img
        // when the registered prefix is /assets.
        (self.url_prefix.ends_with('/') || relative.is_empty() || relative.starts_with('/'))
            .then(|| relative.trim_start_matches('/'))
    }

    fn prefix_len(&self) -> usize {
        self.url_prefix.trim_end_matches('/').len()
    }

    fn look_up(&self, relative: &str) -> StaticLookup {
        // Security: reject path traversal attempts
        if relative.contains("..") || relative.contains('\0') {
            return StaticLookup::Refused;
        }

        // Check for encoded traversal patterns
        let decoded = urlencoding::decode(relative).unwrap_or_else(|_| relative.into());
        if decoded.contains("..") {
            return StaticLookup::Refused;
        }

        if crate::stdlib::http_server::names_hidden_file(relative) {
            return StaticLookup::Refused;
        }

        // Served-extension allowlist: unlisted, extensionless and dotfile paths are not served.
        let extensions = self.options.extensions.as_deref();
        if !crate::stdlib::http_server::static_extension_allowed(relative, extensions) {
            return StaticLookup::Refused;
        }

        // Security: verify canonical path stays within base directory
        let Ok(file) = PathBuf::from(&self.fs_path).join(relative).canonicalize() else {
            return StaticLookup::Missing;
        };
        let inside = std::path::Path::new(&self.fs_path)
            .canonicalize()
            .ok()
            .and_then(|base| file.strip_prefix(base).ok().map(PathBuf::from));
        let Some(inside) = inside.filter(|_| file.is_file()) else {
            return StaticLookup::Refused;
        };
        // The allowlist also governs the resolved target, not just the link name.
        let path = file.to_string_lossy().to_string();
        if !crate::stdlib::http_server::static_extension_allowed(&path, extensions) {
            return StaticLookup::Refused;
        }
        if self.options.middleware && !names_exactly(relative, &inside) {
            return StaticLookup::Refused;
        }
        StaticLookup::File(path)
    }

    /// Whether `file` belongs to a folder inside this one that runs middleware
    /// when this one doesn't: `./public` must not give away `./public/private`.
    fn contains_guarded(&self, file: &str, dirs: &[StaticDir]) -> bool {
        if self.options.middleware || !dirs.iter().any(|dir| dir.options.middleware) {
            return false;
        }
        let real = |dir: &StaticDir| std::path::Path::new(&dir.fs_path).canonicalize().ok();
        let own = real(self);
        dirs.iter()
            .filter(|dir| dir.options.middleware)
            .filter_map(real)
            .any(|inner| {
                std::path::Path::new(file).starts_with(&inner)
                    && own
                        .as_ref()
                        .is_some_and(|own| inner != *own && inner.starts_with(own))
            })
    }
}

/// Whether a request path spells a file's real location. Middleware decides by
/// `req.path`, so it must not see another name for the file: `./private/a`,
/// `PRIVATE/a` where case doesn't matter, or a symbolic link to it. A hard link
/// is a real name of its own, so it can't be told apart. Repeated slashes are
/// fine because `req.path` has them collapsed.
fn names_exactly(relative: &str, inside: &std::path::Path) -> bool {
    !relative.ends_with('/')
        && relative
            .split('/')
            .filter(|part| !part.is_empty())
            .map(std::ffi::OsStr::new)
            .eq(inside.iter())
}

/// Async server state - thread-safe route registry
pub struct AsyncServerState {
    /// Routes with handler names (not actual handlers)
    pub routes: RwLock<Vec<RouteInfo>>,
    /// Static file directories (url_prefix, filesystem_path)
    static_mounts: RwLock<StaticMounts>,
    /// Whether the app registered `on_not_found`.
    has_not_found: std::sync::atomic::AtomicBool,
}

/// The static directories and the code generation that registered them, under
/// one lock so that a request can't pair one reload's folders with another's.
#[derive(Default)]
struct StaticMounts {
    dirs: Vec<StaticDir>,
    generation: u64,
}

impl AsyncServerState {
    pub fn new() -> Self {
        AsyncServerState {
            routes: RwLock::new(Vec::new()),
            static_mounts: Default::default(),
            has_not_found: Default::default(),
        }
    }

    /// Publish the interpreter's route metadata at startup or after a reload.
    /// Never enter a second runtime on a Tokio caller's thread. Only owned
    /// routing data can cross threads, not the interpreter's handler values.
    /// `generation` is the code generation that built `state`.
    pub(crate) fn replace_from(&self, state: &super::http_server::ServerState, generation: u64) {
        self.has_not_found.store(
            state.not_found_handler.is_some(),
            std::sync::atomic::Ordering::Release,
        );
        let routes = state
            .routes
            .iter()
            .map(|(route, _, _)| {
                let rate = state
                    .route_rates
                    .get(&(route.method.clone(), route.pattern.clone()))
                    .copied();
                RouteInfo::new(&route.method, &route.pattern, "handler", rate, route.body)
            })
            .collect();
        let dirs = state
            .static_dirs
            .iter()
            .map(|mount| StaticDir {
                url_prefix: mount.prefix.clone(),
                fs_path: mount.directory.clone(),
                options: mount.options.clone(),
            })
            .collect();
        let publish = move || {
            *self.routes.blocking_write() = routes;
            *self.static_mounts.blocking_write() = StaticMounts { dirs, generation };
        };
        if tokio::runtime::Handle::try_current().is_ok() {
            std::thread::scope(|scope| {
                scope.spawn(publish);
            });
        } else {
            publish();
        }
    }

    /// Register a route pattern
    pub async fn register_route(&self, method: &str, pattern: &str, handler_name: &str) {
        self.register_route_with_rate(method, pattern, handler_name, None)
            .await
    }

    /// Register a route pattern with an optional per-route rate.
    pub async fn register_route_with_rate(
        &self,
        method: &str,
        pattern: &str,
        handler_name: &str,
        rate: Option<crate::stdlib::rate_limit::RouteRate>,
    ) {
        let info = RouteInfo::new(method, pattern, handler_name, rate, RouteBody::default());
        self.routes.write().await.push(info);
    }

    /// Register a static directory
    pub async fn register_static_dir(&self, url_prefix: &str, fs_path: &str) {
        self.register_static_dir_with_extensions(url_prefix, fs_path, None)
            .await
    }

    /// Register a static directory with an optional served-extension allowlist.
    pub async fn register_static_dir_with_extensions(
        &self,
        url_prefix: &str,
        fs_path: &str,
        extensions: Option<Vec<String>>,
    ) {
        let mut mounts = self.static_mounts.write().await;
        mounts.dirs.push(StaticDir {
            url_prefix: url_prefix.to_string(),
            fs_path: fs_path.to_string(),
            options: StaticOptions {
                extensions,
                ..Default::default()
            },
        });
    }

    /// Find a matching route and return handler name + params
    pub async fn find_route(
        &self,
        method: &str,
        path: &str,
    ) -> Option<(String, HashMap<String, String>)> {
        self.find_route_with_rate(method, path)
            .await
            .map(|m| (m.handler_name, m.params))
    }

    /// Find a matching route with its identity and per-route rate.
    pub async fn find_route_with_rate(&self, method: &str, path: &str) -> Option<RouteMatch> {
        let routes = self.routes.read().await;
        let found = |info: &RouteInfo| {
            match_route(path, &info.route).map(|params| RouteMatch {
                handler_name: info.handler_name.clone(),
                params,
                route_id: Arc::clone(&info.route_id),
                rate: info.rate,
                body: info.body,
            })
        };
        for info in routes.iter() {
            if info.route.method == method {
                if let Some(m) = found(info) {
                    return Some(m);
                }
            }
        }

        // HEAD falls back to GET (RFC 9110 §9.3.2)
        if method == "HEAD" {
            for info in routes.iter() {
                if info.route.method == "GET" {
                    if let Some(m) = found(info) {
                        return Some(m);
                    }
                }
            }
        }

        None
    }

    /// Check if path matches a static directory
    ///
    /// Security: validates against path traversal attacks by rejecting ".." segments,
    /// null bytes, and encoded traversal patterns, then verifying the canonical path
    /// stays within the base directory. The file may still need the folder's
    /// middleware to run before anyone can have it.
    /// @since v0.3.14
    pub async fn find_static_file(&self, path: &str) -> Option<String> {
        self.find_static(path).await?.file
    }

    /// What the static directories have for a path. None when no directory has
    /// the file and none runs middleware there.
    ///
    /// A directory that runs middleware owns its prefix: public directories
    /// answer under it only with a longer prefix of their own.
    async fn find_static(&self, path: &str) -> Option<StaticMatch> {
        let mounts = self.static_mounts.read().await;
        let dirs = &mounts.dirs;
        // The path middleware sees, so `//members/a` is under `/members` here too.
        let seen = crate::stdlib::http_server::request_path(path);
        let guarded = || {
            dirs.iter()
                .filter(|dir| dir.options.middleware)
                .filter_map(|dir| Some((dir, dir.relative(&seen)?)))
        };
        let owner = guarded().map(|(dir, _)| dir.prefix_len()).max();

        for dir in dirs.iter().filter(|dir| !dir.options.middleware) {
            if Some(dir.prefix_len()) <= owner {
                continue;
            }
            let Some(relative) = dir.relative(path) else {
                continue;
            };
            match dir.look_up(relative) {
                // Middleware expects this file under its own folder's prefix.
                StaticLookup::File(file) if dir.contains_guarded(&file, dirs) => {}
                StaticLookup::File(file) => {
                    return Some(StaticMatch {
                        file: Some(file),
                        middleware: false,
                        generation: mounts.generation,
                    })
                }
                StaticLookup::Missing => {}
                StaticLookup::Refused => break,
            }
        }

        owner?;
        // The closest folder decides. One it refuses isn't looked for further out.
        let mut guarded: Vec<_> = guarded().collect();
        guarded.sort_by_key(|(dir, _)| std::cmp::Reverse(dir.prefix_len()));
        let found = guarded
            .into_iter()
            .map(|(dir, relative)| dir.look_up(relative))
            .find(|found| !matches!(found, StaticLookup::Missing));
        Some(StaticMatch {
            file: match found {
                Some(StaticLookup::File(file)) => Some(file),
                _ => None,
            },
            middleware: true,
            generation: mounts.generation,
        })
    }

    /// Get route count
    pub async fn route_count(&self) -> usize {
        self.routes.read().await.len()
    }

    /// Get static dir count
    pub async fn static_dir_count(&self) -> usize {
        self.static_mounts.read().await.dirs.len()
    }

    /// Clear all routes (for hot-reload)
    pub async fn clear_routes(&self) {
        let mut routes = self.routes.write().await;
        routes.clear();
    }

    /// Clear all static directories (for hot-reload)
    pub async fn clear_static_dirs(&self) {
        self.static_mounts.write().await.dirs.clear();
    }

    /// Clear all state (routes and static dirs) for hot-reload
    pub async fn clear(&self) {
        self.clear_routes().await;
        self.clear_static_dirs().await;
    }

    /// Synchronous version of clear for use from non-async context
    pub fn clear_blocking(&self, rt: &tokio::runtime::Runtime) {
        rt.block_on(self.clear());
    }

    /// Synchronous version of register_route for use from non-async context
    pub fn register_route_blocking(
        &self,
        rt: &tokio::runtime::Runtime,
        method: &str,
        pattern: &str,
        handler_name: &str,
    ) {
        rt.block_on(self.register_route(method, pattern, handler_name));
    }

    /// Synchronous `register_route_with_rate`.
    pub fn register_route_with_rate_blocking(
        &self,
        rt: &tokio::runtime::Runtime,
        method: &str,
        pattern: &str,
        handler_name: &str,
        rate: Option<crate::stdlib::rate_limit::RouteRate>,
    ) {
        rt.block_on(self.register_route_with_rate(method, pattern, handler_name, rate));
    }

    /// Synchronous version of register_static_dir for use from non-async context
    pub fn register_static_dir_blocking(
        &self,
        rt: &tokio::runtime::Runtime,
        url_prefix: &str,
        fs_path: &str,
        extensions: Option<Vec<String>>,
    ) {
        rt.block_on(self.register_static_dir_with_extensions(url_prefix, fs_path, extensions));
    }
}

impl Default for AsyncServerState {
    fn default() -> Self {
        Self::new()
    }
}

/// Parse a route pattern into segments
pub fn parse_route_pattern(pattern: &str) -> Vec<RouteSegment> {
    pattern
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|segment| {
            if segment.starts_with('{') && segment.ends_with('}') {
                RouteSegment::Param(segment[1..segment.len() - 1].to_string())
            } else {
                RouteSegment::Static(segment.to_string())
            }
        })
        .collect()
}

/// Match a URL path against a route
pub fn match_route(path: &str, route: &Route) -> Option<HashMap<String, String>> {
    let path_segments: Vec<&str> = crate::stdlib::http_server::route_path_segments(path).collect();
    let route_segments = &route.segments;

    // Handle root path specially
    if path == "/" && route_segments.is_empty() {
        return Some(HashMap::new());
    }

    if path_segments.len() != route_segments.len() {
        return None;
    }

    let mut params = HashMap::new();

    for (path_seg, route_seg) in path_segments.iter().zip(route_segments.iter()) {
        match route_seg {
            RouteSegment::Static(expected) => {
                if path_seg != expected {
                    return None;
                }
            }
            RouteSegment::Param(name) => {
                params.insert(name.clone(), path_seg.to_string());
            }
        }
    }

    Some(params)
}

/// State shared between all request handlers
#[derive(Clone)]
pub struct AppState {
    /// Handle to send requests to the interpreter
    pub interpreter: SharedHandle,
    /// Route registry for matching requests
    pub routes: Arc<AsyncServerState>,
    /// Whether running in production mode (controls error page detail)
    pub is_production: bool,
    /// Pre-computed CSP header (header_name, header_value) if configured
    pub csp_header: Option<(String, String)>,
    /// The memory that all request bodies share.
    pub(crate) uploads: Arc<UploadSpace>,
}

/// A request body over the route or server limit.
#[derive(Debug, PartialEq)]
struct BodyTooLarge {
    limit: usize,
    /// The length the request declared, when that alone was over the limit.
    declared: Option<u64>,
}

/// Why a request body could not be read.
#[derive(Debug)]
enum BodyReadError {
    TooLarge(BodyTooLarge),
    NoRoom(Refusal),
    Failed(IntentError),
    Storage(std::io::Error),
}

/// Read a request body, refusing one over `limit` bytes.
///
/// hyper closes a connection whose request body was left unread, and a client
/// that is still sending then gets a broken connection instead of the 413. So
/// a refused body of at most twice the limit is read to its end and
/// discarded. A larger one is refused where it stands: unread if its length
/// was declared, otherwise once twice the limit has been read.
///
/// `refuse_immediately` skips that drain for explicit route limits and for
/// clients waiting on `Expect: 100-continue` with a declared length. Hyper
/// will not send `100 Continue` when the body is never polled.
///
/// Memory follows the data received. A body that arrives in pieces is
/// gathered into one buffer, so what is held depends on the body's size and
/// not on how it was split. Nothing is allocated from the limit or from a
/// declared length, and a refused body is not kept. All bodies together stay
/// within `space`.
async fn read_limited_body(
    body: Body,
    limit: usize,
    refuse_immediately: bool,
    space: &Arc<UploadSpace>,
    started: Instant,
) -> std::result::Result<(axum::body::Bytes, CompleteBody), BodyReadError> {
    use axum::body::HttpBody as _;
    use futures_util::StreamExt as _;

    let max_read = if refuse_immediately {
        limit as u64
    } else {
        (limit as u64).saturating_mul(2)
    };
    // hyper reports a Content-Length as the body's exact size, so the lower
    // bound is the declared length. A chunked body reports none.
    let declared = body.size_hint().lower();
    let mut refused = None;
    if declared > limit as u64 {
        let too_large = BodyTooLarge {
            limit,
            declared: Some(declared),
        };
        if declared > max_read {
            return Err(BodyReadError::TooLarge(too_large));
        }
        refused = Some(too_large);
    }

    // The usual small body arrives as one chunk and is passed on as it is.
    // Further chunks are copied into `rest`: a list of chunks would cost a
    // handle for each, which for a body sent in tiny chunks is many times
    // the body.
    let mut only: Option<axum::body::Bytes> = None;
    let mut rest: Vec<u8> = Vec::new();
    let mut read = 0u64;
    let expected = if body.size_hint().exact().is_some() {
        declared
    } else {
        limit as u64
    };
    let mut upload = space.begin(expected, started);
    let mut chunks = body.into_data_stream();
    while let Some(chunk) = upload
        .or_dropped(chunks.next())
        .await
        .map_err(BodyReadError::NoRoom)?
    {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            // Already refused: a client that gave up does not change the answer.
            Err(_) if refused.is_some() => break,
            Err(e) => {
                return Err(BodyReadError::Failed(IntentError::runtime_error(format!(
                    "Failed to read body: {}",
                    e
                ))))
            }
        };
        read = read.saturating_add(chunk.len() as u64);
        if refused.is_none() && read > limit as u64 {
            refused = Some(BodyTooLarge {
                limit,
                declared: None,
            });
            only = None;
            rest = Vec::new();
            upload.release();
        }
        let kept = if refused.is_none() { read as usize } else { 0 };
        upload
            .receive(chunk.len(), kept)
            .await
            .map_err(BodyReadError::NoRoom)?;
        if refused.is_none() {
            match only.take() {
                None if rest.is_empty() => only = Some(chunk),
                first => {
                    if let Some(first) = first {
                        rest.extend_from_slice(&first);
                    }
                    rest.extend_from_slice(&chunk);
                }
            }
        } else if read > max_read {
            break;
        }
    }
    match refused {
        Some(too_large) => Err(BodyReadError::TooLarge(too_large)),
        None => Ok((only.unwrap_or_else(|| rest.into()), upload.complete())),
    }
}

/// Create the private file on the blocking pool. The TempPath travels with
/// the request, so cancellation at any await also cleans up partial files.
async fn spool_body_to_file(
    body: Body,
    limit: usize,
) -> std::result::Result<BodyFile, BodyReadError> {
    use axum::body::HttpBody as _;

    // Refuse before creating a file or polling the body (100 Continue).
    let declared = body.size_hint().lower();
    if declared > limit as u64 {
        return Err(BodyReadError::TooLarge(BodyTooLarge {
            limit,
            declared: Some(declared),
        }));
    }
    let upload = tokio::task::spawn_blocking(|| {
        let dir = std::env::var_os("NTNT_UPLOAD_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        // NamedTempFile uses exclusive creation and mode 0600 on Unix.
        tempfile::Builder::new()
            .prefix("ntnt-upload-")
            .rand_bytes(16)
            .tempfile_in(dir)
    })
    .await
    .map_err(|e| BodyReadError::Storage(std::io::Error::other(e)))?
    .map_err(BodyReadError::Storage)?;
    if upload.path().to_str().is_none() {
        return Err(BodyReadError::Storage(std::io::Error::other(
            "Upload path is not UTF-8",
        )));
    }
    write_upload(body, limit, upload).await
}

async fn write_upload(
    body: Body,
    limit: usize,
    upload: tempfile::NamedTempFile,
) -> std::result::Result<BodyFile, BodyReadError> {
    use futures_util::StreamExt as _;
    use sha2::{Digest, Sha256};
    use tokio::io::AsyncWriteExt as _;

    let (file, path) = upload.into_parts();
    let mut writer =
        tokio::io::BufWriter::with_capacity(64 * 1024, tokio::fs::File::from_std(file));
    let mut hash = Sha256::new();
    let mut size = 0usize;
    let mut chunks = body.into_data_stream();
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(|e| {
            BodyReadError::Failed(IntentError::runtime_error(format!(
                "Failed to read body: {e}"
            )))
        })?;
        if chunk.len() > limit - size {
            return Err(BodyReadError::TooLarge(BodyTooLarge {
                limit,
                declared: None,
            }));
        }
        writer
            .write_all(&chunk)
            .await
            .map_err(BodyReadError::Storage)?;
        hash.update(&chunk);
        size += chunk.len();
    }
    // Tokio can report the last write error only on flush. Close before
    // dispatch so even platforms with restrictive rename rules can move it.
    writer.flush().await.map_err(BodyReadError::Storage)?;
    drop(writer);
    Ok(BodyFile {
        path,
        size: i64::try_from(size).map_err(|_| {
            BodyReadError::Storage(std::io::Error::other("Upload size exceeds NTNT Int"))
        })?,
        sha256: hex::encode(hash.finalize()),
    })
}

/// Convert everything but the body.
fn bridge_request_without_body(
    req: &Request<Body>,
    params: HashMap<String, String>,
    peer_addr: SocketAddr,
) -> BridgeRequest {
    let method = req.method().to_string();
    let uri = req.uri();
    let path = crate::stdlib::http_server::request_path(uri.path());
    let url = uri.to_string();
    let query = uri.query().unwrap_or("").to_string();

    // Parse query params (URL-decode values)
    let mut query_params = HashMap::new();
    if !query.is_empty() {
        for pair in query.split('&') {
            if let Some((key, value)) = pair.split_once('=') {
                // URL-decode the value to handle encoded characters like %2F -> /
                let decoded_value = urlencoding::decode(value)
                    .unwrap_or_else(|_| value.into())
                    .to_string();
                query_params.insert(key.to_string(), decoded_value);
            }
        }
    }

    // Extract headers
    let mut headers = HashMap::new();
    let mut client_ip = None;
    for (name, value) in req.headers() {
        if let Ok(v) = value.to_str() {
            let key = name.to_string().to_lowercase();
            if key == "x-forwarded-for" {
                client_ip = Some(v.split(',').next().unwrap_or(v).trim().to_string());
            }
            // HTTP/2 lets a browser send its cookies in several fields.
            if key == "cookie" {
                let cookies: &mut String = headers.entry(key).or_default();
                if !cookies.is_empty() {
                    cookies.push_str("; ");
                }
                cookies.push_str(v);
                continue;
            }
            headers.insert(key, v.to_string());
        }
    }
    // HTTP/2 names the host in the request target instead.
    if let Some(authority) = uri.authority() {
        headers
            .entry("host".to_string())
            .or_insert_with(|| authority.to_string());
    }

    // Trusted client IP (NTNT_TRUSTED_PROXIES); `ip` keeps legacy behaviour.
    let trusted_client_ip = crate::stdlib::client_ip::resolve_string(peer_addr.ip(), |name| {
        req.headers()
            .get_all(name)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect()
    });

    BridgeRequest {
        method,
        path,
        url,
        query,
        query_params,
        params,
        headers,
        body: String::new(),
        body_bytes: Vec::new(),
        body_file: None,
        id: uuid::Uuid::new_v4().to_string(),
        ip: client_ip.unwrap_or_else(|| peer_addr.ip().to_string()),
        peer_ip: peer_addr.ip().to_string(),
        client_ip: trusted_client_ip,
        protocol: "http".to_string(),
    }
}

/// Closes the connection a request came in on.
#[derive(Clone)]
struct CloseConnection(tokio_util::sync::CancellationToken);

/// When a request arrived. Its timeout runs from here.
#[derive(Clone, Copy)]
struct RequestStart(Instant);

/// Read the body into `request`, up to the route's limit or the server's.
async fn read_body(
    req: Request<Body>,
    mut request: BridgeRequest,
    options: RouteBody,
    space: &Arc<UploadSpace>,
) -> std::result::Result<(BridgeRequest, Option<CompleteBody>), BodyReadError> {
    let started = req
        .extensions()
        .get::<RequestStart>()
        .map_or_else(Instant::now, |start| start.0);
    let limit = options
        .max_body
        .unwrap_or_else(|| super::http_server::get_security_config().max_body_size);
    if options.file {
        let upload = spool_body_to_file(req.into_body(), limit).await?;
        request.body_file = Some(Arc::new(upload));
        return Ok((request, None));
    }
    let refuse_immediately = options.max_body.is_some()
        || (req.headers().contains_key(header::CONTENT_LENGTH)
            && req
                .headers()
                .get(header::EXPECT)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| value.trim().eq_ignore_ascii_case("100-continue")));
    let (body, held) =
        read_limited_body(req.into_body(), limit, refuse_immediately, space, started).await?;
    if super::http_bridge::is_multipart_request(&request.headers) {
        request.body_bytes = body.into();
    } else {
        // Valid text is not copied. The rest is made into text by the worker.
        match String::from_utf8(body.into()) {
            Ok(text) => request.body = text,
            Err(bytes) => request.body_bytes = bytes.into_bytes(),
        }
    }
    Ok((request, Some(held)))
}

/// Convert BridgeResponse to Axum response
async fn bridge_to_axum_response(
    resp: BridgeResponse,
    csp_header: Option<(&str, &str)>,
    request: &FileRequest,
    upgrade: Option<PendingUpgrade>,
) -> Response<Body> {
    let status = StatusCode::from_u16(resp.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    if let Some(spec) = resp.ws.as_ref() {
        // Same rule as SSE: only a successful final response upgrades.
        // Denials, redirects and errors are sent as ordinary HTTP and the
        // held upgrade is dropped without opening a connection.
        if status.is_success() {
            return ws_to_axum_response(spec, resp.headers, upgrade, csp_header);
        }
    }
    if let Some(spec) = resp.sse.as_ref() {
        // The stream opens only for a successful, final, non-HEAD response.
        // Denials, redirects and errors from middleware/handlers carry no
        // stream description, so they never subscribe.
        if status.is_success() && !request.is_head {
            return sse_to_axum_response(
                spec,
                resp.headers,
                status,
                csp_header,
                request.connection.clone(),
            );
        }
    }
    if let Some(spec) = resp.file.as_deref().filter(|_| status == StatusCode::OK) {
        let mut response = serve_file(FileSource::Handler(spec), request).await;
        // Even text downloads must retain their exact byte representation.
        response.extensions_mut().insert(Uncompressed::Download);
        let headers = response.headers_mut();
        headers.insert(
            header::X_CONTENT_TYPE_OPTIONS,
            header::HeaderValue::from_static("nosniff"),
        );
        for (key, value) in resp.headers {
            let Ok(name) = header::HeaderName::try_from(key) else {
                continue;
            };
            // Preserve cookies and middleware headers, never stale framing or
            // representation metadata (including on a 304, 404 or 416).
            if matches!(
                name.as_str(),
                "content-type"
                    | "content-length"
                    | "content-range"
                    | "content-encoding"
                    | "content-disposition"
                    | "transfer-encoding"
                    | "accept-ranges"
                    | "etag"
                    | "last-modified"
                    | "cache-control"
                    | "x-content-type-options"
                    | "server"
            ) {
                continue;
            }
            if let Ok(value) = header::HeaderValue::from_str(&value) {
                headers.append(name, value);
            }
        }
        apply_csp(&mut response, csp_header);
        return response;
    }

    let mut response = Response::builder().status(status);

    for (key, value) in resp.headers {
        if let Ok(name) = header::HeaderName::try_from(key.as_str()) {
            if let Ok(val) = header::HeaderValue::from_str(&value) {
                response = response.header(name, val);
            }
        }
    }

    // Add server header
    response = response.header("server", "ntnt-async");

    let mut resp = response.body(Body::from(resp.body)).unwrap_or_else(|_| {
        Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .body(Body::from("Failed to build response"))
            .unwrap()
    });
    apply_csp(&mut resp, csp_header);
    resp
}

/// The WebSocket upgrade taken from a request before the interpreter sees it.
/// Reconstructed headers are not upgrade authority; this is.
pub(crate) struct PendingUpgrade {
    upgrade: Option<axum::extract::ws::WebSocketUpgrade>,
    /// `None`: no Origin header. `Some(None)`: present but not valid text.
    origin: Option<Option<String>>,
}

/// Take the upgrade from a request that asks for one, leaving every other
/// request untouched. A malformed upgrade is remembered as `upgrade: None`.
async fn take_ws_upgrade(req: Request<Body>) -> (Request<Body>, Option<PendingUpgrade>) {
    use axum::extract::FromRequestParts;
    let asks = req
        .headers()
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    if !asks {
        return (req, None);
    }
    let origin = req
        .headers()
        .get(header::ORIGIN)
        .map(|v| v.to_str().ok().map(str::to_string));
    let (mut parts, body) = req.into_parts();
    let upgrade = axum::extract::ws::WebSocketUpgrade::from_request_parts(&mut parts, &())
        .await
        .ok();
    (
        Request::from_parts(parts, body),
        Some(PendingUpgrade { upgrade, origin }),
    )
}

/// Headers the WebSocket handshake owns; application headers may not set them.
const WS_FIXED_HEADERS: [&str; 9] = [
    "connection",
    "upgrade",
    "sec-websocket-accept",
    "sec-websocket-protocol",
    "sec-websocket-extensions",
    "content-length",
    "content-encoding",
    "content-type",
    "transfer-encoding",
];

/// Preserve the exact bytes and framing of downloads and WebSocket refusals.
#[derive(Clone, Copy)]
enum Uncompressed {
    Download,
    WsRefusal,
}

/// A refused handshake: plain text, no upgrade, no connection opened.
fn ws_refusal(
    status: StatusCode,
    message: &'static str,
    csp: Option<(&str, &str)>,
) -> Response<Body> {
    let mut builder = Response::builder()
        .status(status)
        // Compression middleware can erase the size hint even for identity
        // bodies. Keep finite refusals explicitly framed for upgrade proxies.
        .header(header::CONTENT_LENGTH, message.len())
        .header("content-type", "text/plain; charset=utf-8")
        .header("cache-control", "no-store")
        .header("server", "ntnt-async");
    if status == StatusCode::SERVICE_UNAVAILABLE {
        builder = builder.header("retry-after", "5");
    }
    let mut resp = builder.body(Body::from(message)).expect("static response");
    resp.extensions_mut().insert(Uncompressed::WsRefusal);
    apply_csp(&mut resp, csp);
    resp
}

/// Upgrade an admitted WebSocket. Application headers (cookies, custom) go on
/// the 101 response; handshake headers are fixed by the protocol.
fn ws_to_axum_response(
    spec: &crate::stdlib::websocket::WsSpec,
    headers: Vec<(String, String)>,
    pending: Option<PendingUpgrade>,
    csp: Option<(&str, &str)>,
) -> Response<Body> {
    use crate::stdlib::realtime::{admit_connection, OpenError};
    let Some(PendingUpgrade {
        upgrade: Some(upgrade),
        origin,
    }) = pending
    else {
        return ws_refusal(StatusCode::BAD_REQUEST, "WebSocket upgrade required", csp);
    };
    let origin = match origin {
        None => None,
        Some(Some(origin)) => Some(origin),
        Some(None) => return ws_refusal(StatusCode::FORBIDDEN, "Origin not allowed", csp),
    };
    if !spec.origins().allows(origin.as_deref()) {
        return ws_refusal(StatusCode::FORBIDDEN, "Origin not allowed", csp);
    }
    if !spec.ready() {
        return ws_refusal(
            StatusCode::SERVICE_UNAVAILABLE,
            "WebSocket callbacks are not available",
            csp,
        );
    }
    let (permit, shutdown, max_event_bytes) = match admit_connection() {
        Ok(admitted) => admitted,
        Err(OpenError::ShuttingDown) => {
            return ws_refusal(
                StatusCode::SERVICE_UNAVAILABLE,
                "Server is shutting down",
                csp,
            )
        }
        Err(OpenError::TooManyStreams) => {
            return ws_refusal(
                StatusCode::SERVICE_UNAVAILABLE,
                "Too many open realtime connections",
                csp,
            )
        }
    };
    let max_message = crate::stdlib::websocket::effective_max_message(max_event_bytes);
    let owner = crate::stdlib::websocket::OwnerGuard::new();
    let spec = spec.clone();
    // Explicit codec limits instead of the 64 MiB defaults. Writes go out
    // eagerly; one message plus control frames may wait in the codec.
    let upgrade = upgrade
        .max_message_size(max_message)
        .max_frame_size(max_message)
        .write_buffer_size(0)
        .max_write_buffer_size(max_message.saturating_add(16 * 1024));
    // If the upgrade never completes, the callback is dropped with the permit.
    let mut resp = upgrade.on_upgrade(move |socket| {
        crate::stdlib::websocket::run(socket, spec, permit, owner, shutdown, max_message)
    });
    for (key, value) in headers {
        if WS_FIXED_HEADERS.contains(&key.to_ascii_lowercase().as_str()) {
            continue;
        }
        if let (Ok(name), Ok(val)) = (
            header::HeaderName::try_from(key.as_str()),
            header::HeaderValue::from_str(&value),
        ) {
            resp.headers_mut().append(name, val);
        }
    }
    resp.headers_mut().insert(
        header::SERVER,
        header::HeaderValue::from_static("ntnt-async"),
    );
    apply_csp(&mut resp, csp);
    resp
}

/// Protocol-fixed SSE headers that application headers may not override.
const SSE_FIXED_HEADERS: [&str; 6] = [
    "content-type",
    "content-length",
    "content-encoding",
    "cache-control",
    "x-accel-buffering",
    "transfer-encoding",
];

/// Attach a live SSE body. Application headers (cookies, CORS, custom) are
/// preserved; framing/caching headers are fixed by the protocol.
fn sse_to_axum_response(
    spec: &crate::stdlib::realtime::SseSpec,
    headers: Vec<(String, String)>,
    status: StatusCode,
    csp_header: Option<(&str, &str)>,
    connection: Option<tokio_util::sync::CancellationToken>,
) -> Response<Body> {
    use crate::stdlib::realtime::{open_stream, OpenError};
    // Application headers (cookies, CORS, custom) apply to the stream and to
    // a refusal alike; framing/caching headers are protocol-fixed.
    let mut builder = Response::builder();
    for (key, value) in headers {
        if SSE_FIXED_HEADERS.contains(&key.to_ascii_lowercase().as_str()) {
            continue;
        }
        if let (Ok(name), Ok(val)) = (
            header::HeaderName::try_from(key.as_str()),
            header::HeaderValue::from_str(&value),
        ) {
            builder = builder.header(name, val);
        }
    }
    let stream = match open_stream(spec, connection) {
        Ok(stream) => stream,
        Err(err) => {
            let message = match err {
                OpenError::ShuttingDown => "Server is shutting down",
                OpenError::TooManyStreams => "Too many open event streams",
            };
            let mut resp = builder
                .status(StatusCode::SERVICE_UNAVAILABLE)
                .header("content-type", "text/plain; charset=utf-8")
                .header("cache-control", "no-store")
                .header("retry-after", "5")
                .header("server", "ntnt-async")
                .body(Body::from(message))
                .unwrap_or_else(|_| {
                    Response::builder()
                        .status(StatusCode::SERVICE_UNAVAILABLE)
                        .body(Body::from(message))
                        .expect("static response")
                });
            apply_csp(&mut resp, csp_header);
            return resp;
        }
    };
    let builder = builder.status(status);
    let mut resp = builder
        .header("content-type", "text/event-stream; charset=utf-8")
        .header("cache-control", "no-store, no-transform")
        .header("x-accel-buffering", "no")
        .header("server", "ntnt-async")
        .body(Body::from_stream(stream))
        .expect("validated SSE headers");
    apply_csp(&mut resp, csp_header);
    resp
}

/// Keep just the file conditions across the interpreter call, which consumes
/// the request. A HEAD describes the whole file, even if it has a Range.
#[derive(Default)]
struct FileRequest {
    is_head: bool,
    if_none_match: Vec<header::HeaderValue>,
    range: Option<header::HeaderValue>,
    if_range: Option<header::HeaderValue>,
    /// Closes the client's connection when cancelled.
    connection: Option<tokio_util::sync::CancellationToken>,
}

impl FileRequest {
    fn from_request(req: &Request<Body>) -> Self {
        use axum::http::Method;
        let is_head = req.method() == Method::HEAD;
        let connection = req
            .extensions()
            .get::<CloseConnection>()
            .map(|close| close.0.clone());
        if !is_head && req.method() != Method::GET {
            return Self {
                connection,
                ..Self::default()
            };
        }
        let headers = req.headers();
        let mut ranges = headers.get_all(header::RANGE).iter();
        let range = match (ranges.next(), ranges.next()) {
            (Some(value), None) if !is_head => Some(value.clone()),
            _ => None,
        };
        Self {
            is_head,
            if_none_match: headers
                .get_all(header::IF_NONE_MATCH)
                .iter()
                .cloned()
                .collect(),
            range,
            if_range: headers.get(header::IF_RANGE).cloned(),
            connection,
        }
    }

    fn not_modified(&self, etag: Option<&str>) -> bool {
        // If-None-Match uses weak comparison. A wildcard only requires
        // that the selected file exists, even without an ETag.
        fn opaque(tag: &str) -> &str {
            tag.strip_prefix("W/").unwrap_or(tag)
        }
        if let [value] = self.if_none_match.as_slice() {
            if value.to_str().is_ok_and(|v| v.trim() == "*") {
                return true;
            }
        }
        let Some(current) = etag.map(opaque) else {
            return false;
        };
        // Entity tags can contain commas; only split outside the quotes.
        self.if_none_match.iter().any(|value| {
            let Ok(tags) = value.to_str() else {
                return false;
            };
            let mut quoted = false;
            tags.split(|ch| {
                if ch == '"' {
                    quoted = !quoted;
                }
                ch == ',' && !quoted
            })
            .any(|tag| opaque(tag.trim()) == current)
        })
    }
}

/// A file request's `Range` header resolved against the file size
/// (RFC 9110 §14). Only a single range is served; anything else gets the
/// whole file, which is always a valid answer.
#[derive(Debug, PartialEq, Eq)]
enum ByteRange {
    /// No usable range: none sent, another unit, several ranges, or malformed.
    Whole,
    /// Bytes `start..=end`, both inside the file.
    Part { start: u64, end: u64 },
    /// The range starts at or past the end of the file (416).
    Unsatisfiable,
}

fn resolve_byte_range(range: Option<&str>, size: u64) -> ByteRange {
    let Some((unit, spec)) = range.and_then(|value| value.split_once('=')) else {
        return ByteRange::Whole;
    };
    // Several ranges would need a multipart/byteranges body.
    if !unit.trim().eq_ignore_ascii_case("bytes") || spec.contains(',') {
        return ByteRange::Whole;
    }
    let Some((first, last)) = spec.trim().split_once('-') else {
        return ByteRange::Whole;
    };
    // Digits only: `str::parse` would also accept a leading `+`.
    let number = |digits: &str| {
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        digits.parse::<u64>().ok()
    };
    if first.is_empty() {
        // `-N`: the last N bytes, or the whole file when it is shorter.
        return match number(last) {
            None => ByteRange::Whole,
            Some(0) => ByteRange::Unsatisfiable,
            Some(_) if size == 0 => ByteRange::Whole,
            Some(n) => ByteRange::Part {
                start: size - n.min(size),
                end: size - 1,
            },
        };
    }
    let Some(start) = number(first) else {
        return ByteRange::Whole;
    };
    let end = if last.is_empty() {
        u64::MAX
    } else {
        match number(last) {
            Some(end) if end >= start => end,
            // Malformed, or ends before it starts: ignore the header.
            _ => return ByteRange::Whole,
        }
    };
    if start >= size {
        return ByteRange::Unsatisfiable;
    }
    ByteRange::Part {
        start,
        end: end.min(size - 1),
    }
}

enum FileSource<'a> {
    Static(&'a str),
    Handler(&'a FileSpec),
}

// A handler can select unrelated files at one URL. Include the opened
// file's identity and change time even when size and mtime are preserved.
// Hash the metadata to keep host identifiers opaque. This is not a digest
// of the bytes: timestamp granularity limits detection of in-place edits.
#[cfg(unix)]
fn download_etag(metadata: &std::fs::Metadata) -> Option<String> {
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::MetadataExt;

    if metadata.ino() == 0 || metadata.ctime() == 0 {
        return None;
    }
    let key = format!(
        "{}:{}:{}:{}:{}:{}:{}",
        metadata.dev(),
        metadata.ino(),
        metadata.ctime(),
        metadata.ctime_nsec(),
        metadata.len(),
        metadata.mtime(),
        metadata.mtime_nsec()
    );
    Some(format!("W/\"{:x}\"", Sha256::digest(key)))
}

#[cfg(not(unix))]
fn download_etag(_: &std::fs::Metadata) -> Option<String> {
    None
}

/// Both static mounts and send_file use one descriptor for validators,
/// seeking and bounded streaming. Only the response body retains it.
async fn serve_file(source: FileSource<'_>, request: &FileRequest) -> Response<Body> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    use tokio_util::io::ReaderStream;

    let (file_path, mime_type, cache_control, ranges) = match source {
        FileSource::Static(path) => {
            let mime = get_mime_type(path);
            // Only media is exempt from compression on static mounts.
            let ranges = mime.starts_with("video/") || mime.starts_with("audio/");
            (path, mime, cache_control_for(path), ranges)
        }
        FileSource::Handler(spec) => (
            spec.path.as_str(),
            spec.content_type.as_str(),
            spec.cache_control.as_str(),
            true,
        ),
    };
    let opened = async {
        let mut options = tokio::fs::OpenOptions::new();
        options.read(true);
        // A FIFO must not tie up a blocking worker waiting for a writer.
        #[cfg(unix)]
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
        let file = options.open(file_path).await?;
        let metadata = file.metadata().await?;
        Ok::<_, std::io::Error>((file, metadata))
    };
    let (mut file, metadata) = match opened.await {
        Ok(opened) if opened.1.is_file() => opened,
        _ => {
            return Response::builder()
                .status(StatusCode::NOT_FOUND)
                .header("content-type", "text/plain")
                .body(Body::from("File not found"))
                .unwrap();
        }
    };

    let etag = match source {
        FileSource::Handler(_) => download_etag(&metadata),
        FileSource::Static(_) => Some(if let Ok(mtime) = metadata.modified() {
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
        }),
    };

    let mut builder = Response::builder()
        .header(header::CACHE_CONTROL, cache_control)
        .header(header::SERVER, "ntnt-async");
    if let Some(tag) = &etag {
        builder = builder.header(header::ETAG, tag);
    }
    if let FileSource::Handler(spec) = source {
        // Report the file's mtime, but don't use a date alone to validate
        // the handler's selection: different files can have the same mtime.
        if let Ok(modified) = metadata.modified() {
            let date = chrono::DateTime::<chrono::Utc>::from(modified);
            builder = builder.header(
                header::LAST_MODIFIED,
                date.format("%a, %d %b %Y %H:%M:%S GMT").to_string(),
            );
        }
        if let Some(disposition) = &spec.disposition {
            builder = builder.header(header::CONTENT_DISPOSITION, disposition);
        }
    }
    if request.not_modified(etag.as_deref()) {
        return builder
            .status(StatusCode::NOT_MODIFIED)
            .body(Body::empty())
            .unwrap();
    }

    // If-Range requires strong comparison. Handler downloads never have
    // a strong validator, so any If-Range requests the whole file.
    let range = match &request.if_range {
        _ if !ranges => None,
        Some(_) if matches!(source, FileSource::Handler(_)) => None,
        Some(validator) if validator.to_str().map(str::trim).ok() != etag.as_deref() => None,
        _ => request.range.as_ref().and_then(|v| v.to_str().ok()),
    };
    let file_size = metadata.len();
    let (status, start, len) = match resolve_byte_range(range, file_size) {
        ByteRange::Whole => (StatusCode::OK, 0, file_size),
        ByteRange::Part { start, end } => (StatusCode::PARTIAL_CONTENT, start, end - start + 1),
        ByteRange::Unsatisfiable => {
            return Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header("content-range", format!("bytes */{file_size}"))
                .header("content-type", "text/plain; charset=utf-8")
                .header("server", "ntnt-async")
                .body(Body::from("Range Not Satisfiable"))
                .unwrap();
        }
    };

    let failed = || {
        Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .body(Body::from("Failed to read file"))
            .unwrap()
    };
    if start > 0 && file.seek(std::io::SeekFrom::Start(start)).await.is_err() {
        failed()
    } else {
        builder = builder
            .status(status)
            .header("content-type", mime_type)
            .header("content-length", len);
        if ranges {
            builder = builder.header("accept-ranges", "bytes");
        }
        if status == StatusCode::PARTIAL_CONTENT {
            builder = builder.header(
                "content-range",
                format!("bytes {start}-{}/{file_size}", start + len - 1),
            );
        }
        // Stream instead of loading the file into memory (~8KB buffer); `take`
        // holds the body to the Content-Length sent even if the file grows.
        let body = if request.is_head {
            Body::empty()
        } else {
            Body::from_stream(ReaderStream::new(file.take(len)))
        };
        builder.body(body).unwrap_or_else(|_| failed())
    }
}

/// Returns appropriate Cache-Control header based on file type.
/// Images/fonts get long cache (1 year, immutable). CSS/JS get 1 day. HTML gets no-cache.
pub(super) fn cache_control_for(file_path: &str) -> &'static str {
    let ext = file_path.rsplit('.').next().unwrap_or("").to_lowercase();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "svg" | "ico" | "webp" | "avif" | "woff" | "woff2"
        | "ttf" | "eot" => "public, max-age=31536000, immutable",
        "css" | "js" => "public, max-age=86400",
        "html" | "htm" => "no-cache",
        _ => "public, max-age=3600",
    }
}

// Empty reads and WebSocket upgrades stay on the shared queue unless the
// published route needs a file. Even empty writes can create a body file.
fn needs_body_refresh(
    empty: bool,
    method: &axum::http::Method,
    route: Option<&RouteMatch>,
) -> bool {
    !empty
        || !matches!(*method, axum::http::Method::GET | axum::http::Method::HEAD)
        || route.is_some_and(|r| r.body.file || r.body.before_body)
}

/// Dispatch a dynamic route, a file behind middleware or a miss.
#[allow(clippy::too_many_arguments)]
async fn dispatch_dynamic(
    state: &AppState,
    req: Request<Body>,
    matched: Option<RouteMatch>,
    guarded: Option<GuardedFile>,
    peer_addr: SocketAddr,
    method: &axum::http::Method,
    path: &str,
    csp_ref: Option<(&str, &str)>,
) -> Response<Body> {
    // Hold any WebSocket upgrade before conversion consumes the request.
    let (req, upgrade) = take_ws_upgrade(req).await;
    let file_request = FileRequest::from_request(&req);
    let (handler_name, params, id, body) = match matched {
        Some(m) => (m.handler_name, m.params, Some(m.route_id), m.body),
        None => Default::default(),
    };
    let mut prepared = (!state.is_production).then(|| PreparedRoute {
        id,
        body,
        refresh: req
            .extensions()
            .get::<super::http_bridge::RouteRefresh>()
            .copied()
            .unwrap_or_default(),
        approved_by: None,
    });
    let accepts_json = accepts_json(req.headers());
    let request = bridge_request_without_body(&req, params, peer_addr);
    let refused = if body.before_body {
        let check = state
            .interpreter
            .call_before_body(request.clone(), prepared.clone())
            .await;
        match check {
            Ok(Ok(code)) => {
                if let Some(prepared) = &mut prepared {
                    prepared.approved_by = Some(code);
                }
                None
            }
            Ok(Err(refusal)) => Some(Ok(refusal)),
            Err(error) => Some(Err(error)),
        }
    } else {
        None
    };
    use axum::body::HttpBody as _;
    let unread = refused.is_some() && !req.body().is_end_stream();
    let answer = match refused {
        Some(answer) => Ok(answer),
        None => match read_body(req, request, body, &state.uploads).await {
            Ok((request, held)) => Ok(state
                .interpreter
                .call_prepared(request, prepared, guarded, held)
                .await),
            Err(e) => Err(e),
        },
    };
    let mut response = match answer {
        Ok(answer) => match answer {
            Ok(response) => {
                let download = response.file.is_some();
                let mut reply =
                    bridge_to_axum_response(response, csp_ref, &file_request, upgrade).await;
                // Cover both middleware denials retaining the file spec and
                // errors from the sender before listener defaults are merged.
                if download
                    && (reply.status().is_client_error() || reply.status().is_server_error())
                {
                    reply.headers_mut().insert(
                        header::CACHE_CONTROL,
                        header::HeaderValue::from_static("private, no-store"),
                    );
                }
                reply
            }
            Err(e) => {
                let error_msg = format!("{}", e);
                // Structured error log — always printed regardless of mode
                eprintln!(
                    "[ERROR] {} {} | handler: {} | {}",
                    method, path, handler_name, error_msg
                );
                error_response(
                    500,
                    &error_msg,
                    method.as_ref(),
                    path,
                    &handler_name,
                    state.is_production,
                    csp_ref,
                )
            }
        },
        Err(BodyReadError::NoRoom(refusal)) => no_room_response(
            &refusal,
            method.as_ref(),
            path,
            accepts_json,
            state.is_production,
            csp_ref,
        ),
        Err(error) => body_error_response(
            error,
            body,
            method.as_ref(),
            path,
            state.is_production,
            csp_ref,
        ),
    };

    if unread {
        // What is left of the body would be read as the next request.
        response.headers_mut().insert(
            header::CONNECTION,
            header::HeaderValue::from_static("close"),
        );
    }

    // HEAD responses: preserve status + headers, strip body (RFC 9110 §9.3.2)
    if *method == axum::http::Method::HEAD {
        *response.body_mut() = Body::empty();
    }

    response
}

fn add_rate_headers(response: &mut Response<Body>, d: &crate::stdlib::rate_limit::Decision) {
    let h = response.headers_mut();
    for (name, value) in [
        ("ratelimit-limit", d.limit),
        ("ratelimit-remaining", d.remaining),
        ("ratelimit-reset", d.reset_secs),
    ] {
        if let Ok(v) = axum::http::HeaderValue::from_str(&value.to_string()) {
            h.insert(name, v);
        }
    }
}

/// 429 with Retry-After and IETF RateLimit-* headers; text or JSON by Accept.
fn too_many_requests_response(
    d: &crate::stdlib::rate_limit::Decision,
    json: bool,
    csp: Option<(&str, &str)>,
) -> Response<Body> {
    let (ctype, body) = if json {
        (
            "application/json",
            format!(
                "{{\"error\":\"rate_limited\",\"retry_after\":{}}}",
                d.retry_after_secs
            ),
        )
    } else {
        (
            "text/plain; charset=utf-8",
            "Too Many Requests\n".to_string(),
        )
    };
    let mut response = Response::builder()
        .status(429)
        .header("content-type", ctype)
        .header("retry-after", d.retry_after_secs.to_string())
        .header("cache-control", "no-store")
        .body(Body::from(body))
        .unwrap_or_else(|_| Response::new(Body::empty()));
    add_rate_headers(&mut response, d);
    // Same protection headers (CSP, HSTS in production, ...) as other responses.
    apply_csp(&mut response, csp);
    response
}

fn body_error_response(
    error: BodyReadError,
    options: RouteBody,
    method: &str,
    path: &str,
    production: bool,
    csp: Option<(&str, &str)>,
) -> Response<Body> {
    let (status, message) = match error {
        BodyReadError::TooLarge(e) => {
            return body_too_large_response(&e, options, method, path, csp)
        }
        BodyReadError::NoRoom(_) => unreachable!("answered by no_room_response"),
        BodyReadError::Failed(e) => (400, e.to_string()),
        BodyReadError::Storage(e) => (500, format!("Failed to store upload: {e}")),
    };
    eprintln!("[ERROR] {method} {path} | request parse | {message}");
    error_response(status, &message, method, path, "", production, csp)
}

fn accepts_json(headers: &axum::http::HeaderMap) -> bool {
    headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("application/json"))
}

/// The answer to an upload that found no room in memory. Trying again can
/// work, so the visitor is told that instead of being shown a failure.
fn no_room_response(
    refusal: &Refusal,
    method: &str,
    path: &str,
    accepts_json: bool,
    production: bool,
    csp: Option<(&str, &str)>,
) -> Response<Body> {
    let (status, code, message) = match refusal {
        Refusal::Full => (
            503,
            "server_busy",
            "The server is receiving too much at once. Try again in a moment.",
        ),
        Refusal::TooSlow => (
            408,
            "upload_too_slow",
            "The upload was too slow to finish. Try again.",
        ),
    };
    eprintln!("[WARN] {method} {path} | {message}");
    let mut response = if accepts_json {
        let body = serde_json::json!({ "error": code, "message": message }).to_string();
        let mut response = Response::new(Body::from(body));
        *response.status_mut() = StatusCode::from_u16(status).expect("a valid status");
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("application/json"),
        );
        apply_csp(&mut response, csp);
        response
    } else {
        error_response(status, message, method, path, "", production, csp)
    };
    let headers = response.headers_mut();
    headers.insert(header::RETRY_AFTER, header::HeaderValue::from_static("5"));
    // The rest of the body is not read, so the connection can't be reused.
    headers.insert(
        header::CONNECTION,
        header::HeaderValue::from_static("close"),
    );
    response
}

/// 413 for a body over the effective limit, as JSON. The refusal is logged
/// with the setting's name: the request never reaches the application, so
/// this line is the only trace of it.
fn body_too_large_response(
    too_large: &BodyTooLarge,
    options: RouteBody,
    method: &str,
    path: &str,
    csp: Option<(&str, &str)>,
) -> Response<Body> {
    let message = match too_large.declared {
        Some(declared) => format!(
            "Request body too large: {} bytes exceeds limit of {} bytes",
            declared, too_large.limit
        ),
        None => format!(
            "Request body too large: exceeds limit of {} bytes",
            too_large.limit
        ),
    };
    let setting = if options.max_body.is_some() {
        "the max_body route option"
    } else {
        "NTNT_MAX_BODY_SIZE environment variable"
    };
    eprintln!("[WARN] {method} {path} | {message}. Configure with {setting}.");
    let body = serde_json::json!({
        "error": "payload_too_large",
        "message": message,
        "max_body_size": too_large.limit,
    })
    .to_string();
    let mut response = Response::builder()
        .status(StatusCode::PAYLOAD_TOO_LARGE)
        .header("content-type", "application/json")
        // Past twice the limit the body is left unread, and hyper then closes
        // the connection without saying so. Say so, and close in every case.
        .header("connection", "close")
        .header("server", "ntnt-async")
        .body(Body::from(body))
        .unwrap_or_else(|_| Response::new(Body::empty()));
    apply_csp(&mut response, csp);
    response
}

async fn handle_request(
    peer: ConnectInfo<SocketAddr>,
    state: State<AppState>,
    req: Request<Body>,
) -> Response<Body> {
    let mut response = dispatch_request(peer, state, req).await;
    apply_runtime_defaults(&mut response);
    response
}

/// Apply the built-in rate limiter to a request the interpreter will handle.
/// Returns the decision when allowed responses carry its headers, or the 429.
fn check_rate(
    state: &AppState,
    req: &Request<Body>,
    peer_addr: SocketAddr,
    route: Option<(&str, super::rate_limit::RouteRate)>,
    csp_ref: Option<(&str, &str)>,
) -> std::result::Result<Option<super::rate_limit::Decision>, Box<Response<Body>>> {
    let Some(limiter) = state.interpreter.limiter() else {
        return Ok(None);
    };
    let (method, path) = (req.method(), req.uri().path());
    if crate::stdlib::client_ip::no_trusted_proxies()
        && crate::stdlib::client_ip::is_private_peer(peer_addr.ip())
    {
        crate::stdlib::client_ip::warn_private_peer_once(peer_addr.ip());
    }
    let client = crate::stdlib::client_ip::config().resolve(peer_addr.ip(), |name| {
        req.headers()
            .get_all(name)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect()
    });
    let Some(decision) = limiter.check_route(method.as_str(), path, client, route) else {
        return Ok(None);
    };
    if decision.allowed {
        return Ok(limiter.config.headers_on_allowed.then_some(decision));
    }
    if decision.first_trip {
        eprintln!(
            "[WARN] rate_limit: {} {} limited for client {} (retry after {}s)",
            method, path, client, decision.retry_after_secs
        );
    }
    let mut response = too_many_requests_response(&decision, accepts_json(req.headers()), csp_ref);
    if method == axum::http::Method::HEAD {
        *response.body_mut() = Body::empty();
    }
    Err(Box::new(response))
}

pub(crate) async fn dispatch_request(
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    State(state): State<AppState>,
    req: Request<Body>,
) -> Response<Body> {
    let method = req.method().clone();
    let path = req.uri().path().to_string();

    // Pre-compute CSP header ref for this request
    let csp_ref = state
        .csp_header
        .as_ref()
        .map(|(n, v)| (n.as_str(), v.as_str()));

    use axum::body::HttpBody as _;
    let mut req = req;
    req.extensions_mut().insert(RequestStart(Instant::now()));
    let mut route_match = state
        .routes
        .find_route_with_rate(method.as_str(), &path)
        .await;
    let is_read = method == axum::http::Method::GET || method == axum::http::Method::HEAD;
    let mut refresh = !state.is_production
        && (needs_body_refresh(req.body().is_end_stream(), &method, route_match.as_ref())
            // The file must come from the folders the reloaded middleware expects.
            || (route_match.is_none()
                && is_read
                && matches!(
                    state.routes.find_static(&path).await,
                    Some(StaticMatch { middleware: true, .. })
                )));
    let mut rate_headers = None;
    // Check the published bucket before scheduling interpreter work. Rematch
    // after reload, but never debit an unchanged bucket twice.
    loop {
        if let Some(matched) = &route_match {
            let route = matched.rate.map(|r| (&*matched.route_id, r));
            match check_rate(&state, &req, peer_addr, route, csp_ref) {
                Ok(headers) => rate_headers = headers.or(rate_headers),
                Err(limited) => return *limited,
            }
        }
        if !refresh {
            break;
        }
        refresh = false;
        let dynamic = match state
            .interpreter
            .refresh_routes(method.as_str(), &path)
            .await
        {
            Ok(Some(mode)) => mode,
            Ok(None) => {
                let message = "Application setup failed during hot reload. Check the server log and fix the source.";
                return error_response(503, message, method.as_str(), &path, "", false, csp_ref);
            }
            Err(e) => {
                return error_response(
                    500,
                    &e.to_string(),
                    method.as_str(),
                    &path,
                    "",
                    false,
                    csp_ref,
                )
            }
        };
        req.extensions_mut().insert(dynamic);
        let previous = route_match;
        route_match = state
            .routes
            .find_route_with_rate(method.as_str(), &path)
            .await;
        let Some(current) = &route_match else { break };
        if let Some(prior) = previous {
            if prior.rate == current.rate
                && (current.rate.is_none() || prior.route_id == current.route_id)
            {
                break;
            }
            if prior.route_id == current.route_id && state.interpreter.limiter().is_some() {
                return error_response(
                    503,
                    "Route rate changed. Retry the request.",
                    method.as_str(),
                    &path,
                    "",
                    false,
                    csp_ref,
                );
            }
        }
        rate_headers = None;
    }
    match route_match {
        Some(matched) => {
            let mut response = dispatch_dynamic(
                &state,
                req,
                Some(matched),
                None,
                peer_addr,
                &method,
                &path,
                csp_ref,
            )
            .await;
            if let Some(decision) = rate_headers {
                add_rate_headers(&mut response, &decision);
            }
            response
        }
        None => {
            // No dynamic route - check static files (GET and HEAD)
            let file_request = FileRequest::from_request(&req);
            let mut guarded = None;
            if is_read {
                match state.routes.find_static(&path).await {
                    Some(StaticMatch {
                        file,
                        middleware: true,
                        generation,
                    }) => guarded = Some(GuardedFile::new(file, generation)),
                    Some(StaticMatch {
                        file: Some(file), ..
                    }) => {
                        let mut response =
                            serve_file(FileSource::Static(&file), &file_request).await;
                        apply_csp(&mut response, csp_ref);

                        // HEAD responses: preserve status + headers, strip body (RFC 9110 §9.3.2)
                        if method == axum::http::Method::HEAD {
                            *response.body_mut() = Body::empty();
                        }

                        return response;
                    }
                    _ => {}
                }
            }

            let has_not_found = state
                .routes
                .has_not_found
                .load(std::sync::atomic::Ordering::Acquire);
            if guarded.is_none() && !has_not_found && state.is_production {
                return error_response(
                    404,
                    "Not Found",
                    method.as_ref(),
                    &path,
                    "",
                    state.is_production,
                    csp_ref,
                );
            }

            // Middleware or on_not_found is application code, so the request
            // counts like a route's.
            if guarded.is_some() || has_not_found {
                match check_rate(&state, &req, peer_addr, None, csp_ref) {
                    Ok(headers) => rate_headers = headers,
                    Err(limited) => return *limited,
                }
            }

            // A genuine development miss still enforces the server limit and
            // goes through the interpreter for CORS and the normal 404.
            let mut response = dispatch_dynamic(
                &state, req, None, guarded, peer_addr, &method, &path, csp_ref,
            )
            .await;
            if let Some(decision) = rate_headers {
                add_rate_headers(&mut response, &decision);
            }
            response
        }
    }
}

/// Generate an error response with proper HTML page.
/// In dev mode: shows full error details for debugging.
/// In prod mode: shows a clean, user-friendly page without internals.
/// Always logs structured error to stderr regardless of mode.
fn error_response(
    status: u16,
    error: &str,
    method: &str,
    path: &str,
    handler: &str,
    is_production: bool,
    csp_header: Option<(&str, &str)>,
) -> Response<Body> {
    let status_text = match status {
        400 => "Bad Request",
        404 => "Not Found",
        408 => "Request Timeout",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Error",
    };

    let body = if is_production {
        // Production: clean page, no internals leaked
        format!(
            r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>{status} {status_text}</title>
<style>
*{{margin:0;padding:0;box-sizing:border-box}}
body{{font-family:system-ui,-apple-system,sans-serif;background:#09090b;color:#fafafa;display:flex;align-items:center;justify-content:center;min-height:100vh;padding:2rem}}
.err{{text-align:center;max-width:480px}}
.code{{font-size:6rem;font-weight:800;color:#c084fc;line-height:1}}
.msg{{font-size:1.25rem;color:#a1a1aa;margin:1rem 0 2rem}}
a{{color:#c084fc;text-decoration:none}}a:hover{{text-decoration:underline}}
</style>
</head>
<body><div class="err">
<div class="code">{status}</div>
<div class="msg">{status_text}</div>
<p style="color:#52525b;font-size:0.85rem;margin-bottom:1.5rem">Something went wrong processing your request.</p>
<a href="/">← Back to Home</a>
</div></body></html>"#,
            status = status,
            status_text = status_text,
        )
    } else {
        // Dev mode: full error details for debugging
        let handler_info = if handler.is_empty() {
            String::new()
        } else {
            format!(
                r#"<div class="detail"><span class="label">Handler</span><span class="value">{}</span></div>"#,
                html_escape_str(handler)
            )
        };

        format!(
            r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>{status} {status_text} — ntnt</title>
<style>
*{{margin:0;padding:0;box-sizing:border-box}}
body{{font-family:system-ui,-apple-system,sans-serif;background:#09090b;color:#fafafa;padding:2rem}}
.container{{max-width:800px;margin:0 auto}}
.header{{display:flex;align-items:baseline;gap:1rem;margin-bottom:1.5rem;padding-bottom:1rem;border-bottom:1px solid #27272a}}
.code{{font-size:3rem;font-weight:800;color:#ef4444;line-height:1}}
.title{{font-size:1.5rem;color:#a1a1aa}}
.error-box{{background:#1c1c1e;border:1px solid #ef4444;border-radius:12px;padding:1.25rem;margin-bottom:1.5rem;font-family:'JetBrains Mono',monospace;font-size:0.9rem;line-height:1.6;color:#fca5a5;white-space:pre-wrap;word-break:break-word;overflow-x:auto}}
.details{{background:#18181b;border:1px solid #27272a;border-radius:12px;padding:1.25rem;margin-bottom:1.5rem}}
.detail{{display:flex;gap:1rem;padding:0.5rem 0;border-bottom:1px solid #1e1e21}}
.detail:last-child{{border-bottom:none}}
.label{{color:#71717a;font-size:0.8rem;text-transform:uppercase;letter-spacing:0.05em;min-width:80px;flex-shrink:0}}
.value{{font-family:'JetBrains Mono',monospace;font-size:0.85rem;color:#e4e4e7}}
.hint{{background:#1a1a2e;border:1px solid #312e81;border-radius:12px;padding:1.25rem;color:#a5b4fc;font-size:0.85rem;line-height:1.6}}
.hint strong{{color:#c084fc}}
.footer{{margin-top:2rem;color:#3f3f46;font-size:0.75rem;text-align:center}}
</style>
</head>
<body><div class="container">
<div class="header"><div class="code">{status}</div><div class="title">{status_text}</div></div>
<div class="error-box">{error}</div>
<div class="details">
<div class="detail"><span class="label">Route</span><span class="value">{method} {path}</span></div>
{handler_info}
</div>
<div class="hint">
<strong>💡 Dev Mode</strong> — This page is only shown when <code>NTNT_ENV</code> is not set to <code>production</code>.<br>
Set <code>NTNT_ENV=production</code> to show a clean error page to users.
</div>
<div class="footer">ntnt error handler · <a href="/" style="color:#52525b">home</a></div>
</div></body></html>"#,
            status = status,
            status_text = status_text,
            error = html_escape_str(error),
            method = method,
            path = html_escape_str(path),
            handler_info = handler_info,
        )
    };

    let status_code = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut resp = Response::builder()
        .status(status_code)
        .header("content-type", "text/html; charset=utf-8")
        .header("server", "ntnt-async")
        .body(Body::from(body))
        .unwrap_or_else(|_| {
            Response::builder()
                .status(StatusCode::INTERNAL_SERVER_ERROR)
                .body(Body::from("Internal Server Error"))
                .unwrap()
        });
    apply_csp(&mut resp, csp_header);
    resp
}

/// Escape HTML special characters in error messages
fn html_escape_str(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[derive(Clone)]
pub(crate) enum TestShutdown {
    Client(tokio::sync::watch::Receiver<()>),
    Flag(Arc<std::sync::atomic::AtomicBool>),
}

pub(crate) struct TestListener {
    pub shutdown: TestShutdown,
    pub listening: Option<std::sync::mpsc::Sender<Option<SocketAddr>>>,
    pub middleware: usize,
}

/// Configuration for the async server
#[derive(Clone)]
pub struct AsyncServerConfig {
    pub readiness: bool,
    pub fixture_headers: super::http_server::FixtureHeaders,
    pub startup: Option<std::sync::mpsc::SyncSender<()>>,
    pub port: u16,
    pub host: String,
    pub enable_compression: bool,
    pub request_timeout_secs: u64,
    /// Upper bound. The open file limit usually sets a lower one.
    pub max_connections: usize,
    pub num_workers: usize,
    /// Set when workers can be added while the others wait.
    pub max_workers: Option<usize>,
    pub cors_config: Option<CorsConfig>,
    pub csp_config: Option<CspConfig>,
}

impl Default for AsyncServerConfig {
    fn default() -> Self {
        AsyncServerConfig {
            readiness: false,
            fixture_headers: super::http_server::FixtureHeaders::default(),
            startup: None,
            port: 8080,
            host: "0.0.0.0".to_string(),
            enable_compression: true,
            request_timeout_secs: 30,
            max_connections: 10_000,
            num_workers: 1,
            max_workers: None,
            cors_config: None,
            csp_config: None,
        }
    }
}

/// Build a tower-http CorsLayer from CorsConfig
fn cors_layer_from_config(config: &CorsConfig) -> CorsLayer {
    use tower_http::cors::{AllowHeaders, AllowMethods, AllowOrigin, Any};

    let mut layer = CorsLayer::new();

    // Origins
    let has_wildcard = config.origins.iter().any(|o| o == "*");
    if has_wildcard && !config.credentials {
        layer = layer.allow_origin(Any);
    } else if has_wildcard && config.credentials {
        // CORS spec: credentials + wildcard = mirror the request origin
        layer = layer.allow_origin(AllowOrigin::mirror_request());
    } else {
        let origins: Vec<header::HeaderValue> = config
            .origins
            .iter()
            .filter_map(|o| header::HeaderValue::from_str(o).ok())
            .collect();
        layer = layer.allow_origin(AllowOrigin::list(origins));
    }

    // Methods
    let methods: Vec<axum::http::Method> = config
        .methods
        .iter()
        .filter_map(|m| axum::http::Method::from_bytes(m.as_bytes()).ok())
        .collect();
    layer = layer.allow_methods(AllowMethods::list(methods));

    // Headers
    let headers: Vec<header::HeaderName> = config
        .headers
        .iter()
        .filter_map(|h| header::HeaderName::from_bytes(h.as_bytes()).ok())
        .collect();
    layer = layer.allow_headers(AllowHeaders::list(headers));

    // Credentials
    if config.credentials {
        layer = layer.allow_credentials(true);
    }

    // Max age
    layer = layer.max_age(Duration::from_secs(config.max_age.max(0) as u64));

    layer
}

/// Start the async HTTP server with interpreter bridge
///
/// This is the main entry point for production async servers.
///
/// After a shutdown signal, this returns once connections drain or the
/// request-timeout drain limit expires. Connections still open at the limit
/// are spawned tasks on the caller's runtime: the caller must shut that
/// runtime down after this returns to close them.
pub async fn start_server_with_bridge(
    config: AsyncServerConfig,
    interpreter_handle: SharedHandle,
    routes: Arc<AsyncServerState>,
) -> Result<()> {
    start_server_with_headers(
        config,
        interpreter_handle,
        routes,
        Default::default(),
        None,
        None,
    )
    .await
}

pub(crate) async fn start_server_with_headers(
    config: AsyncServerConfig,
    interpreter_handle: SharedHandle,
    routes: Arc<AsyncServerState>,
    defaults: axum::http::HeaderMap,
    test: Option<TestListener>,
    intent_port_report: Option<std::fs::File>,
) -> Result<()> {
    let addr = SocketAddr::new(
        config
            .host
            .parse()
            .map_err(|e| IntentError::runtime_error(format!("Invalid address: {e}")))?,
        config.port,
    );

    let route_count = routes.route_count().await;
    let static_count = routes.static_dir_count().await;

    let is_production = std::env::var("NTNT_ENV")
        .map(|v| v == "production" || v == "prod")
        .unwrap_or(false);

    let app = build_app(&config, interpreter_handle, routes, is_production, defaults);
    #[cfg(test)]
    if std::env::var_os("NTNT_TEST_TRACE_STARTUP").is_some() {
        println!("BIND_ATTEMPT");
    }
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| IntentError::runtime_error(format!("Failed to bind: {e}")))?;
    let addr = listener
        .local_addr()
        .map_err(|e| IntentError::runtime_error(format!("Failed to inspect listener: {e}")))?;
    // A supervisor may send SIGTERM as soon as it sees the ready line.
    // Subscribe after a successful bind, before publishing any startup report.
    let shutdown = match &test {
        Some(listener) => Shutdown::Test(listener.shutdown.clone()),
        None => Shutdown::live()?,
    };
    if config.readiness {
        super::http_server::emit_readiness(addr)?;
        #[cfg(all(test, unix))]
        if std::env::var_os("NTNT_WORKER_FAULT_SOURCE").is_some()
            && std::env::var_os("NTNT_TEST_TERM_ON_READY").is_some()
        {
            // SAFETY: target only this isolated test child, before the accept loop runs.
            assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
        }
    }
    if let Some(startup) = &config.startup {
        startup
            .send(())
            .map_err(|_| IntentError::runtime_error("HTTP startup receiver closed"))?;
    }
    if let Some(mut report) = intent_port_report {
        use std::io::Write;
        report
            .write_all(&addr.port().to_be_bytes())
            .map_err(|e| IntentError::runtime_error(format!("Cannot report HTTP port: {e}")))?;
    }
    if let Some(test) = test {
        if let Some(listening) = test.listening {
            // The flag API's observer is optional; only the owned client
            // must receive the address before the fixture can serve.
            if listening.send(Some(addr)).is_err()
                && matches!(test.shutdown, TestShutdown::Client(_))
            {
                return Err(IntentError::runtime_error("HTTP test client disconnected"));
            }
        }
        println!("Starting test server on http://{addr}");
        if route_count > 0 {
            println!("Routes registered: {route_count}");
        }
        if static_count > 0 {
            println!("Static directories: {static_count}");
        }
        if test.middleware > 0 {
            println!("Middleware: {}", test.middleware);
        }
        return serve_connections(listener, app, &config, shutdown).await;
    }
    // Show user-friendly URL (0.0.0.0 means all interfaces, so use localhost for display)
    let display_url = if addr.ip().is_unspecified() {
        format!("http://localhost:{}", addr.port())
    } else {
        format!("http://{}", addr)
    };

    let hot_reload_status = if is_production { "disabled" } else { "enabled" };

    println!();
    println!("🚀 Server running — visit {}", display_url);
    println!(
        "   Routes: {}  |  Static: {}  |  Workers: {}  |  Hot-reload: {}",
        route_count,
        static_count,
        match config.max_workers {
            Some(max) => format!("{}, up to {max}", config.num_workers),
            None => config.num_workers.to_string(),
        },
        hot_reload_status
    );
    println!();
    println!("Press Ctrl+C to stop");

    // Serve connections with our own accept loop (instead of axum::serve) so
    // HTTP/2 buffering can be bounded explicitly: a stalled SSE client must not
    // let hyper buffer megabytes per stream. Graceful shutdown waits for open
    // connections, bounded by the request timeout; connections still open at
    // the deadline are spawned tasks that the caller cancels by shutting the
    // runtime down (see `run_async_http_server`).
    serve_connections(listener, app, &config, shutdown).await
}

/// The router with every middleware layer, shared by the real server and tests.
fn build_app(
    config: &AsyncServerConfig,
    interpreter_handle: SharedHandle,
    routes: Arc<AsyncServerState>,
    is_production: bool,
    defaults: axum::http::HeaderMap,
) -> Router {
    // Pre-compute CSP header value for AppState
    let csp_header = config
        .csp_config
        .as_ref()
        .map(|csp| (csp.header_name().to_string(), csp.to_header_value()));

    let state = AppState {
        interpreter: interpreter_handle,
        routes,
        is_production,
        csp_header,
        uploads: UploadSpace::from_env(Duration::from_secs(config.request_timeout_secs)),
    };

    // Choose once. Without registration the request path needs no extra
    // layer or shared header state. Configured listeners finalize outside
    // CORS and timeouts, which can respond without running the handler.
    let mut app = if defaults.is_empty() {
        Router::new().fallback(handle_request)
    } else {
        Router::new().fallback(dispatch_request)
    }
    .with_state(state);

    // Add middleware layers (last .layer() becomes outermost wrapper)
    // 1. Request timeout
    app = app.layer(TimeoutLayer::new(Duration::from_secs(
        config.request_timeout_secs,
    )));

    // 2. Compression
    if config.enable_compression {
        app = app.layer(
            CompressionLayer::new().compress_when(
                DefaultPredicate::new()
                    // Video and audio are already compressed: gzip would spend CPU
                    // and drop the Content-Length and Accept-Ranges players use.
                    .and(NotForContentType::const_new("video/"))
                    .and(NotForContentType::const_new("audio/"))
                    .and(
                        |_, _, _: &axum::http::HeaderMap, extensions: &axum::http::Extensions| {
                            extensions.get::<Uncompressed>().is_none()
                        },
                    ),
            ),
        );
    }

    // 3. Tracing
    app = app.layer(TraceLayer::new_for_http());

    // 4. CORS (added last = outermost, handles preflight OPTIONS before other layers)
    if let Some(ref cors) = config.cors_config {
        app = app.layer(cors_layer_from_config(cors));
    }

    let policy = config.fixture_headers;
    if defaults.is_empty() && !policy.suppress_server && !policy.suppress_cache_control {
        return app;
    }
    let defaults = (!defaults.is_empty()).then(|| Arc::new(defaults));
    app = app.layer(axum::middleware::map_response(
        move |mut response: Response<Body>| {
            if let Some(defaults) = &defaults {
                let download = matches!(
                    response.extensions().get::<Uncompressed>(),
                    Some(Uncompressed::Download)
                );
                for (name, value) in defaults.iter() {
                    if download && matches!(*name, header::ETAG | header::LAST_MODIFIED) {
                        continue;
                    }
                    if !response.headers().contains_key(name) {
                        response.headers_mut().insert(name.clone(), value.clone());
                    }
                }
                apply_runtime_defaults(&mut response);
            }
            if policy.suppress_server {
                response.headers_mut().remove(header::SERVER);
            }
            if policy.suppress_cache_control {
                response.headers_mut().remove(header::CACHE_CONTROL);
            }
            std::future::ready(response)
        },
    ));
    app
}

/// Serve on an already-bound listener with the production router and
/// connection settings. For integration tests that need the bound address.
#[doc(hidden)]
pub async fn serve_on_listener(
    listener: tokio::net::TcpListener,
    config: AsyncServerConfig,
    interpreter_handle: SharedHandle,
    routes: Arc<AsyncServerState>,
) -> Result<()> {
    let is_production = std::env::var("NTNT_ENV")
        .map(|v| v == "production" || v == "prod")
        .unwrap_or(false);
    let app = build_app(
        &config,
        interpreter_handle,
        routes,
        is_production,
        Default::default(),
    );
    serve_connections(listener, app, &config, Shutdown::live()?).await
}

/// HTTP/2 concurrent streams allowed per connection.
const H2_MAX_CONCURRENT_STREAMS: u32 = 128;
/// HTTP/2 bytes hyper may buffer per stream before applying backpressure.
const H2_MAX_SEND_BUF: usize = 64 * 1024;
/// The most read ahead on one HTTP/1 connection, and so the longest request
/// head. An upload waiting for room holds this much, times every connection.
const H1_MAX_BUF: usize = 64 * 1024;
/// How long an HTTP/1 connection may take to send its next request's headers,
/// idle time included. Any connection gets the same for its first request. Proxies reuse idle connections for up to 10 minutes, and
/// one closed just as it is reused fails that request.
const H1_NEXT_REQUEST_LIMIT: Duration = Duration::from_secs(620);

async fn serve_connections(
    listener: tokio::net::TcpListener,
    app: Router,
    config: &AsyncServerConfig,
    shutdown: Shutdown,
) -> Result<()> {
    use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
    use hyper_util::server::conn::auto::Builder;

    let mut builder = Builder::new(TokioExecutor::new());
    builder
        .http2()
        .max_concurrent_streams(H2_MAX_CONCURRENT_STREAMS)
        .max_send_buf_size(H2_MAX_SEND_BUF);
    builder
        .http1()
        .max_buf_size(H1_MAX_BUF)
        .timer(TokioTimer::new())
        .header_read_timeout(H1_NEXT_REQUEST_LIMIT);
    let connections = Connections::new(config.max_connections);
    let graceful = hyper_util::server::graceful::GracefulShutdown::new();
    let upgrades_enabled = matches!(shutdown, Shutdown::Live { .. });
    let signal = shutdown.wait();
    tokio::pin!(signal);
    loop {
        let (stream, remote) = tokio::select! {
            _ = &mut signal => break,
            accepted = listener.accept() => match accepted {
                Ok(pair) => pair,
                Err(_) => {
                    // Transient accept errors (e.g. EMFILE): back off briefly.
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            },
        };
        let stream = tokio::select! {
            _ = &mut signal => break,
            stream = connections.admit(stream) => stream,
        };
        let app = app.clone();
        let activity = stream.activity().clone();
        let service_activity = activity.clone();
        let service = hyper::service::service_fn(move |mut req: Request<hyper::body::Incoming>| {
            req.extensions_mut().insert(ConnectInfo(remote));
            req.extensions_mut()
                .insert(CloseConnection(service_activity.close_token()));
            let mut app = app.clone();
            let (head, body) = req.into_parts();
            let request = service_activity.request(body);
            async move {
                use tower::Service as _;
                let Some((_handling, body)) = request else {
                    return Err(std::io::ErrorKind::ConnectionAborted.into());
                };
                let response = app.call(Request::from_parts(head, Body::new(body))).await;
                Ok::<_, std::io::Error>(response.unwrap_or_else(|never| match never {}))
            }
        });
        let connection = builder
            .serve_connection_with_upgrades(TokioIo::new(stream), service)
            .into_owned();
        let connection = graceful.watch(connection);
        tokio::spawn(async move {
            tokio::select! {
                _ = connection => {}
                _ = activity.closing(H1_NEXT_REQUEST_LIMIT) => {}
            }
        });
    }
    drop(listener);
    if let Some(limit) =
        drain_connections(graceful, upgrades_enabled, config.request_timeout_secs).await
    {
        eprintln!(
            "[WARN] shutdown drain exceeded {}s; closing remaining connections",
            limit.as_secs()
        );
    }
    Ok(())
}

/// Return the configured limit if its timer wins the shutdown race.
async fn drain_connections(
    graceful: hyper_util::server::graceful::GracefulShutdown,
    upgrades_enabled: bool,
    request_timeout_secs: u64,
) -> Option<Duration> {
    let drain = shutdown_drain_limit(request_timeout_secs);
    // Upgraded sockets leave Hyper's connection tracking, so also wait for
    // their owners to send close frames (shutdown already signalled them).
    let drained = async {
        graceful.shutdown().await;
        if upgrades_enabled {
            crate::stdlib::websocket::wait_for_owners().await;
        }
    };
    tokio::select! {
        _ = drained => None,
        _ = tokio::time::sleep(drain) => Some(drain),
    }
}

/// Maximum time graceful shutdown waits for in-flight connections.
fn shutdown_drain_limit(request_timeout_secs: u64) -> Duration {
    Duration::from_secs(request_timeout_secs.max(1))
}

enum Shutdown {
    Test(TestShutdown),
    Live {
        #[cfg(unix)]
        terminate: tokio::signal::unix::Signal,
    },
}

impl Shutdown {
    fn live() -> Result<Self> {
        Ok(Self::Live {
            #[cfg(unix)]
            terminate: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .map_err(|error| {
                    IntentError::runtime_error(format!("Failed to listen for SIGTERM: {error}"))
                })?,
        })
    }

    async fn wait(self) {
        // Test listeners must not install process-wide signal handlers or tear
        // down runtimes owned by the embedding process.
        match self {
            Self::Test(TestShutdown::Client(mut done)) => {
                let _ = done.changed().await;
            }
            Self::Test(TestShutdown::Flag(flag)) => {
                // Existing Rust embedders signal with an AtomicBool, not a waker.
                while !flag.load(std::sync::atomic::Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
            Self::Live {
                #[cfg(unix)]
                mut terminate,
            } => {
                #[cfg(unix)]
                let terminate = terminate.recv();
                #[cfg(not(unix))]
                let terminate = std::future::pending::<()>();
                tokio::select! {
                    result = tokio::signal::ctrl_c() => result.expect("Failed to install Ctrl+C handler"),
                    _ = terminate => {},
                }
                println!("\n🛑 Shutdown signal received, stopping server...");
                crate::stdlib::shutdown_runtimes();
            }
        }
    }
}

// === Helper functions for creating NTNT response Values ===

/// Create a JSON response Value, rejecting opaque secrets.
pub fn create_json_response(data: &Value, status: i64) -> Result<Value> {
    let json_value = crate::stdlib::json::intent_value_to_json_reject(data)?;
    let json_string = json_value.to_string();
    let mut headers = HashMap::new();
    // Default security headers
    headers.insert(
        "x-content-type-options".to_string(),
        Value::String("nosniff".to_string()),
    );
    headers.insert(
        "x-frame-options".to_string(),
        Value::String("DENY".to_string()),
    );
    headers.insert(
        "referrer-policy".to_string(),
        Value::String("strict-origin-when-cross-origin".to_string()),
    );
    headers.insert(
        "content-type".to_string(),
        Value::String("application/json".to_string()),
    );
    headers.insert(
        "cache-control".to_string(),
        Value::String("no-cache, no-store, must-revalidate".to_string()),
    );

    let mut response = HashMap::new();
    response.insert("status".to_string(), Value::Int(status));
    response.insert("headers".to_string(), Value::Map(headers));
    response.insert("body".to_string(), Value::String(json_string));
    Ok(Value::Map(response))
}

/// Create an error response Value
pub fn create_error_response(status: i64, message: &str) -> Value {
    let mut headers = HashMap::new();
    headers.insert(
        "content-type".to_string(),
        Value::String("text/plain; charset=utf-8".to_string()),
    );

    let mut response = HashMap::new();
    response.insert("status".to_string(), Value::Int(status));
    response.insert("headers".to_string(), Value::Map(headers));
    response.insert("body".to_string(), Value::String(message.to_string()));
    Value::Map(response)
}

#[cfg(test)]
mod send_file_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn shutdown_drain_bounds_an_unread_http1_response() {
        use crate::system_fixture::HANG_GUARD;
        use futures_util::FutureExt;
        use hyper_util::rt::TokioIo;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // The response cannot fit in the transport. No OS send buffer or
        // handler deadline can determine whether the writer is still active.
        for (seconds, limit, resume) in [(0, 1, false), (1, 1, false), (3, 3, false), (3, 3, true)]
        {
            let (mut peer, stream) = tokio::io::duplex(256);
            let service = hyper::service::service_fn(|_| async {
                Ok::<_, std::convert::Infallible>(Response::new(Body::from(vec![b'x'; 4096])))
            });
            let connection = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service);
            let graceful = hyper_util::server::graceful::GracefulShutdown::new();
            let writer = tokio::spawn(graceful.watch(connection));
            peer.write_all(b"GET /big HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            let mut first = [0; 64];
            tokio::time::timeout(HANG_GUARD, peer.read_exact(&mut first))
                .await
                .unwrap()
                .unwrap();
            assert!(first.starts_with(b"HTTP/1.1 200"));

            let limit = Duration::from_secs(limit);
            let mut drain = Box::pin(drain_connections(graceful, false, seconds));
            assert!(drain.as_mut().now_or_never().is_none());
            let tick = Duration::from_millis(1);
            tokio::time::advance(limit - tick).await;
            assert!(drain.as_mut().now_or_never().is_none(), "early shutdown");
            if resume {
                let mut bytes = first.to_vec();
                tokio::time::timeout(HANG_GUARD, peer.read_to_end(&mut bytes))
                    .await
                    .unwrap()
                    .unwrap();
                assert!(bytes.ends_with(&[b'x'; 4096]));
                writer.await.unwrap().unwrap();
                assert_eq!(drain.now_or_never(), Some(None));
            } else {
                tokio::time::advance(tick).await;
                assert_eq!(drain.now_or_never(), Some(Some(limit)));
                assert!(
                    !writer.is_finished(),
                    "the client never drained the response"
                );
                writer.abort();
                assert!(writer.await.unwrap_err().is_cancelled());
            }
        }
    }

    #[test]
    fn http2_requests_keep_their_cookies_and_host() {
        let peer = "198.51.100.7:1".parse().unwrap();
        let headers = |request: Request<Body>| {
            bridge_request_without_body(&request, HashMap::new(), peer).headers
        };
        let request = Request::builder()
            .uri("https://app.example/x")
            .header("cookie", "a=1")
            .header("cookie", "b=2")
            .body(Body::empty())
            .unwrap();
        let split = headers(request);
        assert_eq!(split["cookie"], "a=1; b=2");
        assert_eq!(split["host"], "app.example");
        let request = Request::builder()
            .uri("/x")
            .header("host", "own.example")
            .body(Body::empty())
            .unwrap();
        assert_eq!(headers(request)["host"], "own.example");
    }

    #[tokio::test]
    async fn test_bridge_request_preserves_socket_peer_separately_from_forwarded_ip() {
        let request = Request::builder()
            .method("POST")
            .uri("/email-login")
            .header("x-forwarded-for", "203.0.113.99")
            .header("x-request-id", "client-id")
            .body(Body::from("email=user%40example.com"))
            .unwrap();
        let peer_addr: SocketAddr = "198.51.100.7:43210".parse().unwrap();

        let bridge = bridge_request_without_body(&request, HashMap::new(), peer_addr);

        assert_eq!(bridge.ip, "203.0.113.99");
        assert_eq!(bridge.peer_ip, "198.51.100.7");
        assert_eq!(bridge.headers["x-request-id"], "client-id");
        assert!(uuid::Uuid::parse_str(&bridge.id).is_ok());
        let Value::Map(request_map) = bridge.to_value() else {
            panic!("bridge request should become a request map");
        };
        match request_map.get("peer_ip") {
            Some(Value::String(ip)) => assert_eq!(ip, "198.51.100.7"),
            other => panic!("expected immutable socket peer IP, got {other:?}"),
        }
    }

    #[test]
    fn test_parse_route_pattern() {
        let segments = parse_route_pattern("/users/{id}");
        assert_eq!(segments.len(), 2);
        match &segments[0] {
            RouteSegment::Static(s) => assert_eq!(s, "users"),
            _ => panic!("Expected static segment"),
        }
        match &segments[1] {
            RouteSegment::Param(p) => assert_eq!(p, "id"),
            _ => panic!("Expected param segment"),
        }
    }

    #[test]
    fn test_match_route_basic() {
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
    fn test_resolve_byte_range() {
        use ByteRange::{Part, Unsatisfiable, Whole};
        for (header, size, expected) in [
            (None, 10, Whole),
            (Some("bytes=0-1"), 10, Part { start: 0, end: 1 }),
            (Some("bytes=0-"), 10, Part { start: 0, end: 9 }),
            (Some("bytes=4-4"), 10, Part { start: 4, end: 4 }),
            (Some("bytes=5-500"), 10, Part { start: 5, end: 9 }),
            (Some("bytes=-3"), 10, Part { start: 7, end: 9 }),
            (Some("bytes=-30"), 10, Part { start: 0, end: 9 }),
            (Some("Bytes=9-"), 10, Part { start: 9, end: 9 }),
            (Some(" bytes = 2-3 "), 10, Part { start: 2, end: 3 }),
            (
                Some("bytes=0-18446744073709551615"),
                10,
                Part { start: 0, end: 9 },
            ),
            (Some("bytes=10-"), 10, Unsatisfiable),
            (Some("bytes=10-20"), 10, Unsatisfiable),
            (Some("bytes=-0"), 10, Unsatisfiable),
            (Some("bytes=0-"), 0, Unsatisfiable),
            (Some("bytes=0-0"), 0, Unsatisfiable),
            // The whole of an empty file is no bytes; a 206 cannot say that.
            (Some("bytes=-5"), 0, Whole),
            (Some("bytes=3-2"), 10, Whole),
            (Some("bytes=0-1,4-5"), 10, Whole),
            (Some("items=0-1"), 10, Whole),
            (Some("bytes"), 10, Whole),
            (Some("bytes="), 10, Whole),
            (Some("bytes=-"), 10, Whole),
            (Some("bytes=1"), 10, Whole),
            (Some("bytes=a-b"), 10, Whole),
            (Some("bytes=+1-2"), 10, Whole),
            (Some("bytes=1-+2"), 10, Whole),
            (Some("bytes=--1"), 10, Whole),
            (Some("bytes=99999999999999999999999-"), 10, Whole),
        ] {
            assert_eq!(
                resolve_byte_range(header, size),
                expected,
                "{header:?} of {size}"
            );
        }
    }

    #[test]
    fn test_create_json_response_rejects_nested_secret_values() {
        let data = Value::Map(HashMap::from([(
            "token".to_string(),
            Value::Secret(
                crate::interpreter::SecretValue::new(
                    "ASYNC_RESPONSE_SECRET",
                    "async-response-canary",
                )
                .unwrap(),
            ),
        )]));
        let error = create_json_response(&data, 200).expect_err("secret response must fail closed");
        assert!(error.to_string().contains("Secret"));
        assert!(!error.to_string().contains("async-response-canary"));
    }

    #[test]
    fn test_create_error_response() {
        let resp = create_error_response(404, "Not Found");
        if let Value::Map(map) = resp {
            match map.get("status") {
                Some(Value::Int(404)) => {}
                other => panic!("Expected status 404, got {:?}", other),
            }
            match map.get("body") {
                Some(Value::String(s)) if s == "Not Found" => {}
                other => panic!("Expected body 'Not Found', got {:?}", other),
            }
        } else {
            panic!("Expected Map");
        }
    }

    #[tokio::test]
    async fn test_async_server_state() {
        let state = AsyncServerState::new();
        assert_eq!(state.route_count().await, 0);

        state.register_route("GET", "/test", "test_handler").await;
        assert_eq!(state.route_count().await, 1);

        let found = state.find_route("GET", "/test").await;
        assert!(found.is_some());
        let (handler_name, params) = found.unwrap();
        assert_eq!(handler_name, "test_handler");
        assert!(params.is_empty());

        let not_found = state.find_route("POST", "/test").await;
        assert!(not_found.is_none());
    }

    #[tokio::test]
    async fn test_route_with_params() {
        let state = AsyncServerState::new();
        state.register_route("GET", "/users/{id}", "get_user").await;

        let found = state.find_route("GET", "/users/42").await;
        assert!(found.is_some());
        let (handler_name, params) = found.unwrap();
        assert_eq!(handler_name, "get_user");
        assert_eq!(params.get("id"), Some(&"42".to_string()));
    }

    #[tokio::test]
    async fn test_static_dir_registration() {
        let state = AsyncServerState::new();
        assert_eq!(state.static_dir_count().await, 0);

        state.register_static_dir("/assets", "./public").await;
        assert_eq!(state.static_dir_count().await, 1);
    }

    #[tokio::test]
    async fn test_static_extension_allowlist_async_lookup() {
        let dir =
            std::env::temp_dir().join(format!("ntnt_async_static_ext_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        for name in [
            "a.css",
            "a.sh",
            "a.tnt",
            "index.html",
            "noext",
            ".hidden.css",
        ] {
            std::fs::write(dir.join(name), b"x").unwrap();
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.join("a.tnt"), dir.join("alias.css")).unwrap();
        let state = AsyncServerState::new();
        state
            .register_static_dir_with_extensions(
                "/assets",
                &dir.to_string_lossy(),
                Some(vec!["css".to_string()]),
            )
            .await;
        assert!(state.find_static_file("/assets/a.css").await.is_some());
        for denied in [
            "/assets/a.sh",
            "/assets/a.tnt",
            "/assets/index.html",
            "/assets/noext",
            "/assets/.hidden.css",
        ] {
            assert!(state.find_static_file(denied).await.is_none(), "{denied}");
        }
        #[cfg(unix)]
        assert!(
            state.find_static_file("/assets/alias.css").await.is_none(),
            "symlink target must satisfy the allowlist"
        );
        let open = AsyncServerState::new();
        open.register_static_dir("/assets", &dir.to_string_lossy())
            .await;
        assert!(open.find_static_file("/assets/a.sh").await.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_head_falls_back_to_get_route() {
        let state = AsyncServerState::new();
        state.register_route("GET", "/", "home_handler").await;

        // HEAD should match a GET route (RFC 9110 §9.3.2)
        let found = state.find_route("HEAD", "/").await;
        assert!(found.is_some(), "HEAD should fall back to GET route");
        let (handler_name, params) = found.unwrap();
        assert_eq!(handler_name, "home_handler");
        assert!(params.is_empty());
    }

    #[tokio::test]
    async fn test_head_falls_back_to_get_with_params() {
        let state = AsyncServerState::new();
        state.register_route("GET", "/users/{id}", "get_user").await;

        // HEAD should match GET route with params
        let found = state.find_route("HEAD", "/users/42").await;
        assert!(found.is_some(), "HEAD should fall back to GET route");
        let (handler_name, params) = found.unwrap();
        assert_eq!(handler_name, "get_user");
        assert_eq!(params.get("id"), Some(&"42".to_string()));
    }

    #[tokio::test]
    async fn test_head_prefers_explicit_head_route() {
        let state = AsyncServerState::new();
        state.register_route("HEAD", "/health", "head_health").await;
        state.register_route("GET", "/health", "get_health").await;

        // Explicit HEAD route should be preferred over GET fallback
        let found = state.find_route("HEAD", "/health").await;
        assert!(found.is_some());
        let (handler_name, _) = found.unwrap();
        assert_eq!(handler_name, "head_health");
    }

    #[tokio::test]
    async fn test_head_no_fallback_for_post_routes() {
        let state = AsyncServerState::new();
        state
            .register_route("POST", "/submit", "submit_handler")
            .await;

        // HEAD should NOT match POST routes
        let found = state.find_route("HEAD", "/submit").await;
        assert!(found.is_none(), "HEAD should not fall back to POST routes");
    }

    #[tokio::test]
    async fn test_head_no_match_returns_none() {
        let state = AsyncServerState::new();
        state.register_route("GET", "/users", "list_users").await;

        // HEAD to a non-existent path should return None
        let found = state.find_route("HEAD", "/nonexistent").await;
        assert!(
            found.is_none(),
            "HEAD to non-existent path should return None"
        );
    }

    #[test]
    fn test_cors_layer_from_config_wildcard() {
        let config = CorsConfig::default();
        // Should not panic with wildcard origins
        let _layer = cors_layer_from_config(&config);
    }

    #[test]
    fn test_cors_layer_from_config_specific_origins() {
        let config = CorsConfig {
            origins: vec![
                "https://example.com".to_string(),
                "https://app.example.com".to_string(),
            ],
            methods: vec!["GET".to_string(), "POST".to_string()],
            headers: vec!["Content-Type".to_string(), "Authorization".to_string()],
            credentials: true,
            max_age: 3600,
        };
        let _layer = cors_layer_from_config(&config);
    }

    #[test]
    fn test_cors_layer_from_config_credentials_no_wildcard() {
        // With credentials=true and wildcard origin, uses AllowOrigin::mirror_request()
        // to reflect the request's Origin header (wildcard + credentials is forbidden by spec)
        let config = CorsConfig {
            origins: vec!["*".to_string()],
            credentials: true,
            ..CorsConfig::default()
        };
        let _layer = cors_layer_from_config(&config);
    }

    /// A request body that arrives as `chunks` and counts the chunks taken. It
    /// declares a length the way hyper does for a Content-Length, or none, as
    /// for a chunked body.
    struct TestBody {
        chunks: std::collections::VecDeque<std::io::Result<&'static str>>,
        declared: Option<u64>,
        taken: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl hyper::body::Body for TestBody {
        type Data = axum::body::Bytes;
        type Error = std::io::Error;

        fn poll_frame(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<std::io::Result<hyper::body::Frame<Self::Data>>>> {
            let this = self.get_mut();
            let chunk = this.chunks.pop_front();
            if chunk.is_some() {
                this.taken.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            std::task::Poll::Ready(chunk.map(|chunk| {
                chunk.map(|text| hyper::body::Frame::data(axum::body::Bytes::from(text)))
            }))
        }

        fn size_hint(&self) -> hyper::body::SizeHint {
            match self.declared {
                Some(declared) => hyper::body::SizeHint::with_exact(declared),
                None => hyper::body::SizeHint::default(),
            }
        }
    }

    /// Read `chunks` under a limit of 8 bytes. Returns the result and the
    /// number of chunks taken.
    async fn read_with_limit_8(
        declared: Option<u64>,
        chunks: Vec<std::io::Result<&'static str>>,
    ) -> (std::result::Result<axum::body::Bytes, BodyReadError>, usize) {
        let taken = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let body = Body::new(TestBody {
            chunks: chunks.into(),
            declared,
            taken: taken.clone(),
        });
        let read = read_for_test(body, 8, false).await;
        (read, taken.load(std::sync::atomic::Ordering::SeqCst))
    }

    /// What `read_limited_body` refused, or a panic if it did not refuse.
    fn test_space() -> Arc<UploadSpace> {
        UploadSpace::new(64 * 1024 * 1024, Duration::from_secs(30))
    }

    async fn read_for_test(
        body: Body,
        limit: usize,
        refuse_immediately: bool,
    ) -> std::result::Result<axum::body::Bytes, BodyReadError> {
        read_limited_body(
            body,
            limit,
            refuse_immediately,
            &test_space(),
            Instant::now(),
        )
        .await
        .map(|(body, _)| body)
    }

    fn refusal(read: std::result::Result<axum::body::Bytes, BodyReadError>) -> BodyTooLarge {
        match read {
            Err(BodyReadError::TooLarge(too_large)) => too_large,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn upload_keeps_binary_bytes_until_the_owner_drops() {
        use sha2::{Digest, Sha256};
        let upload = tempfile::NamedTempFile::new().unwrap();
        let path = upload.path().to_path_buf();
        let chunks: [std::io::Result<&[u8]>; 2] = [Ok(b"\xff"), Ok(b"\x00ab")];
        let body = Body::from_stream(futures_util::stream::iter(chunks));
        let file = write_upload(body, 4, upload).await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"\xff\x00ab");
        assert_eq!(file.size, 4);
        assert_eq!(file.sha256, hex::encode(Sha256::digest(b"\xff\x00ab")));
        drop(file);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn upload_cancellation_and_final_write_failure_remove_the_file() {
        // A tiny write fits in the buffer. A read-only handle makes the
        // eventual flush fail deterministically without filling the disk.
        let path = tempfile::NamedTempFile::new().unwrap().into_temp_path();
        let original = path.to_path_buf();
        let read_only = std::fs::File::open(&path).unwrap();
        let upload = tempfile::NamedTempFile::from_parts(read_only, path);
        let result = write_upload(Body::from("data"), 4, upload).await;
        assert!(matches!(result, Err(BodyReadError::Storage(_))));
        assert!(!original.exists());

        let upload = tempfile::NamedTempFile::new().unwrap();
        let path = upload.path().to_path_buf();
        let pending = futures_util::stream::pending::<std::io::Result<bytes::Bytes>>();
        tokio::select! {
            biased;
            _ = write_upload(Body::from_stream(pending), 4, upload) => panic!("unexpected EOF"),
            _ = std::future::ready(()) => {}
        }
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn upload_refusals_do_not_poll_past_the_limit() {
        for declared in [Some(9), None] {
            let taken = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let body = Body::new(TestBody {
                chunks: vec![Ok("12345678"), Ok("9"), Ok("never taken")].into(),
                declared,
                taken: taken.clone(),
            });
            let result = spool_body_to_file(body, 8).await;
            assert!(
                matches!(result, Err(BodyReadError::TooLarge(e)) if e == BodyTooLarge { limit: 8, declared })
            );
            assert_eq!(
                taken.load(std::sync::atomic::Ordering::SeqCst),
                if declared.is_some() { 0 } else { 2 }
            );
        }
    }

    #[tokio::test]
    async fn test_body_up_to_the_limit_is_read_whole() {
        let (declared, _) = read_with_limit_8(Some(8), vec![Ok("1234"), Ok("5678")]).await;
        assert_eq!(&declared.unwrap()[..], b"12345678");

        let (undeclared, _) = read_with_limit_8(None, vec![Ok("123"), Ok("45"), Ok("678")]).await;
        assert_eq!(&undeclared.unwrap()[..], b"12345678");

        let largest = read_for_test(Body::from("ok"), usize::MAX, false)
            .await
            .unwrap();
        assert_eq!(&largest[..], b"ok");
        let empty = read_for_test(Body::empty(), 0, false).await.unwrap();
        assert!(empty.is_empty());
    }

    #[tokio::test]
    async fn test_body_in_many_small_chunks_is_gathered_in_order() {
        // 4 KiB sent a byte at a time, with an empty chunk first and in the middle.
        let text: Vec<u8> = (0..4096u32).map(|i| b'a' + (i % 26) as u8).collect();
        let mut chunks: Vec<std::io::Result<axum::body::Bytes>> =
            vec![Ok(axum::body::Bytes::new())];
        for (i, byte) in text.iter().enumerate() {
            if i == 2000 {
                chunks.push(Ok(axum::body::Bytes::new()));
            }
            chunks.push(Ok(axum::body::Bytes::copy_from_slice(&[*byte])));
        }
        let body = Body::from_stream(futures_util::stream::iter(chunks));
        let read = read_for_test(body, 4096, false).await.unwrap();
        assert_eq!(&read[..], &text[..]);
    }

    #[tokio::test]
    async fn test_expect_continue_over_the_limit_is_refused_unread() {
        // Within twice the limit, where a body sent without `Expect` is read
        // to its end: this client has sent nothing yet, so nothing is taken.
        let taken = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let body = Body::new(TestBody {
            chunks: vec![Ok("12345"), Ok("6789")].into(),
            declared: Some(9),
            taken: taken.clone(),
        });
        let refused = refusal(read_for_test(body, 8, true).await);
        assert_eq!(
            refused,
            BodyTooLarge {
                limit: 8,
                declared: Some(9)
            }
        );
        assert_eq!(taken.load(std::sync::atomic::Ordering::SeqCst), 0);

        // At or under the limit it is read as usual.
        let body = Body::new(TestBody {
            chunks: vec![Ok("1234"), Ok("5678")].into(),
            declared: Some(8),
            taken: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        });
        let read = read_for_test(body, 8, true).await.unwrap();
        assert_eq!(&read[..], b"12345678");
    }

    #[tokio::test]
    async fn test_refused_body_within_twice_the_limit_is_read_to_its_end() {
        // 16 bytes against the limit of 8, with and without a declared length.
        for declared in [Some(16), None] {
            let chunks = vec![Ok("1234"), Ok("5678"), Ok("9"), Ok("0123456")];
            let (read, taken) = read_with_limit_8(declared, chunks).await;
            assert_eq!(refusal(read), BodyTooLarge { limit: 8, declared });
            assert_eq!(taken, 4);
        }
    }

    #[tokio::test]
    async fn test_declared_length_past_twice_the_limit_is_refused_unread() {
        let chunks = vec![Ok("12345678"), Ok("123456789")];
        let (read, taken) = read_with_limit_8(Some(17), chunks).await;
        assert_eq!(
            refusal(read),
            BodyTooLarge {
                limit: 8,
                declared: Some(17)
            }
        );
        assert_eq!(taken, 0);
    }

    #[tokio::test]
    async fn test_undeclared_body_is_cut_off_past_twice_the_limit() {
        let chunks = vec![Ok("12345678"), Ok("12345678"), Ok("9"), Ok("never taken")];
        let (read, taken) = read_with_limit_8(None, chunks).await;
        assert_eq!(
            refusal(read),
            BodyTooLarge {
                limit: 8,
                declared: None
            }
        );
        assert_eq!(taken, 3);
    }

    #[tokio::test]
    async fn test_body_read_failure_is_reported_as_such_unless_already_refused() {
        let lost = || Err(std::io::Error::other("connection lost"));

        let (read, _) = read_with_limit_8(None, vec![Ok("12"), lost()]).await;
        match read {
            Err(BodyReadError::Failed(e)) => {
                assert!(e.to_string().contains("Failed to read body"), "{e}")
            }
            other => panic!("expected a read failure, got {other:?}"),
        }

        let (read, _) = read_with_limit_8(None, vec![Ok("123456789"), lost()]).await;
        refusal(read);
    }

    #[tokio::test]
    async fn test_body_too_large_response_is_413_json_that_closes_the_connection() {
        for (declared, message) in [
            (
                Some(9),
                "Request body too large: 9 bytes exceeds limit of 8 bytes",
            ),
            (None, "Request body too large: exceeds limit of 8 bytes"),
        ] {
            let too_large = BodyTooLarge { limit: 8, declared };
            let response =
                body_too_large_response(&too_large, RouteBody::default(), "POST", "/upload", None);
            assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
            assert_eq!(response.headers()["content-type"], "application/json");
            assert_eq!(response.headers()["connection"], "close");
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(
                json,
                serde_json::json!({
                    "error": "payload_too_large",
                    "message": message,
                    "max_body_size": 8,
                })
            );
        }
    }

    #[tokio::test]
    async fn a_static_match_carries_the_generation_of_its_folders() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "a").unwrap();
        let mut state = crate::stdlib::http_server::ServerState::new();
        state.add_static_mount(
            "/m".into(),
            dir.path().to_string_lossy().into_owned(),
            StaticOptions {
                middleware: true,
                ..Default::default()
            },
        );
        let published = AsyncServerState::new();
        for generation in [3, 4] {
            published.replace_from(&state, generation);
            // Not the process-wide counter, which another reload can move on.
            let found = published.find_static("/m/a.txt").await.unwrap();
            assert_eq!(found.generation, generation);
            assert!(found.file.is_some());
        }
    }
}
