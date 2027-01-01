//! HTTP Bridge - Connects async Axum handlers to the sync NTNT interpreter
//!
//! This module provides the communication layer between the async HTTP server
//! and the synchronous NTNT interpreter worker pool. Each worker has its own
//! Interpreter instance (not thread-safe due to Rc<RefCell<>>), and workers
//! share a multi-consumer channel (flume) for load balancing.
//!
//! ## Architecture
//!
//! ```text
//! ┌─────────────────────────────────────────────────────────────────┐
//! │                     Tokio Async Runtime                         │
//! │  ┌─────────┐  ┌─────────┐  ┌─────────┐                         │
//! │  │ Task 1  │  │ Task 2  │  │ Task N  │  ... (async handlers)   │
//! │  └────┬────┘  └────┬────┘  └────┬────┘                         │
//! │       │            │            │                               │
//! │       └────────────┼────────────┘                               │
//! │                    │                                            │
//! │              ┌─────▼─────┐                                      │
//! │              │  Channel  │  (flume MPMC + oneshot reply)        │
//! │              └─────┬─────┘                                      │
//! └────────────────────┼────────────────────────────────────────────┘
//!                      │
//! ┌────────────────────▼────────────────────────────────────────────┐
//! │                  Worker Pool                                     │
//! │  ┌────────────┐ ┌────────────┐ ┌────────────┐                   │
//! │  │  Worker 1  │ │  Worker 2  │ │  Worker N  │                   │
//! │  │  (own      │ │  (own      │ │  (own      │                   │
//! │  │   Interp.) │ │   Interp.) │ │   Interp.) │                   │
//! │  └────────────┘ └────────────┘ └────────────┘                   │
//! └─────────────────────────────────────────────────────────────────┘
//! ```

use crate::error::{IntentError, Result};
use crate::interpreter::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::oneshot;

/// A completed upload. Dropping the last reference removes the original
/// temporary path. A file moved by the handler survives at its new name.
#[derive(Debug)]
pub struct BodyFile {
    pub path: tempfile::TempPath,
    pub size: i64,
    pub sha256: String,
}

/// An HTTP request that can be sent across thread boundaries
#[derive(Debug, Clone)]
pub struct BridgeRequest {
    /// HTTP method (GET, POST, etc.)
    pub method: String,
    /// Request path (e.g., "/users/123")
    pub path: String,
    /// Full URL including query string
    pub url: String,
    /// Query string (after ?)
    pub query: String,
    /// Parsed query parameters
    pub query_params: HashMap<String, String>,
    /// Route parameters extracted from path (e.g., {id} -> "123")
    pub params: HashMap<String, String>,
    /// HTTP headers (lowercase keys)
    pub headers: HashMap<String, String>,
    /// Request body as string (UTF-8 lossless when possible, lossy for binary bodies)
    pub body: String,
    /// Raw request body bytes for binary-safe handlers such as multipart uploads
    pub body_bytes: Vec<u8>,
    /// Present only on routes with `body: "file"`.
    pub body_file: Option<Arc<BodyFile>>,
    /// Unique request ID
    pub id: String,
    /// Client IP address after application/proxy header handling
    pub ip: String,
    /// Immutable socket peer IP, unaffected by forwarding headers
    pub peer_ip: String,
    /// Client IP trusted only through `NTNT_TRUSTED_PROXIES` (see stdlib::client_ip)
    pub client_ip: String,
    /// Protocol (http/https)
    pub protocol: String,
}

pub(crate) fn is_multipart_request(headers: &HashMap<String, String>) -> bool {
    headers
        .get("content-type")
        .map(|content_type| {
            content_type
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case("multipart/form-data")
        })
        .unwrap_or(false)
}

impl BridgeRequest {
    /// Length of `req.body`, including one whose text is not made yet.
    pub(crate) fn body_len(&self) -> usize {
        if !self.body.is_empty() {
            return self.body.len();
        }
        // Each invalid sequence becomes a three-byte replacement character.
        self.body_bytes
            .utf8_chunks()
            .map(|chunk| chunk.valid().len() + if chunk.invalid().is_empty() { 0 } else { 3 })
            .sum()
    }

    /// Convert to NTNT Value for handler invocation
    pub fn to_value(&self) -> Value {
        self.clone().into_value()
    }

    pub fn into_value(self) -> Value {
        let mut map: HashMap<String, Value> = HashMap::new();
        let multipart = is_multipart_request(&self.headers);
        // A form with files, or a body that isn't valid UTF-8, arrives as
        // bytes only. Its text can be three times as long, so make it here,
        // when a worker is ready to use it.
        let body = if self.body.is_empty() && !self.body_bytes.is_empty() {
            String::from_utf8_lossy(&self.body_bytes).into_owned()
        } else {
            self.body
        };

        map.insert("method".to_string(), Value::String(self.method));
        map.insert("path".to_string(), Value::String(self.path));
        map.insert("url".to_string(), Value::String(self.url));
        map.insert("query".to_string(), Value::String(self.query));
        map.insert("body".to_string(), Value::String(body));
        if let Some(file) = self.body_file {
            map.insert(
                "body_file".into(),
                Value::Map(HashMap::from([
                    (
                        "path".into(),
                        Value::String(file.path.to_string_lossy().into_owned()),
                    ),
                    ("size".into(), Value::Int(file.size)),
                    ("sha256".into(), Value::String(file.sha256.clone())),
                ])),
            );
        }
        let exposed_body_bytes = if multipart {
            Value::byte_array(self.body_bytes)
        } else {
            Value::array(Vec::new())
        };
        map.insert("body_bytes".to_string(), exposed_body_bytes);
        map.insert("id".to_string(), Value::String(self.id));
        map.insert("ip".to_string(), Value::String(self.ip));
        map.insert("peer_ip".to_string(), Value::String(self.peer_ip));
        map.insert("client_ip".to_string(), Value::String(self.client_ip));
        map.insert("protocol".to_string(), Value::String(self.protocol));

        // Query params
        let query_params: HashMap<String, Value> = self
            .query_params
            .into_iter()
            .map(|(k, v)| (k, Value::String(v)))
            .collect();
        map.insert("query_params".to_string(), Value::Map(query_params));

        // Route params
        let params: HashMap<String, Value> = self
            .params
            .into_iter()
            .map(|(k, v)| (k, Value::String(v)))
            .collect();
        map.insert("params".to_string(), Value::Map(params));

        // Headers
        let headers: HashMap<String, Value> = self
            .headers
            .into_iter()
            .map(|(k, v)| (k, Value::String(v)))
            .collect();
        map.insert("headers".to_string(), Value::Map(headers));

        // Empty context map for middleware to populate (e.g., authenticated user, feature flags)
        map.insert("context".to_string(), Value::Map(HashMap::new()));

        Value::Map(map)
    }
}

/// Check a handler's answer and put it in the form it is sent in. Answers that
/// aren't a response map are left to `BridgeResponse::from_value`.
pub(crate) fn sendable(mut response: Value) -> crate::error::Result<Value> {
    if let Value::Map(map) = &mut response {
        make_sendable(map)?;
    }
    Ok(response)
}

/// Make `status` an Int, `body` a String and every header a String or a list of
/// them. `Some` and `Ok` give the value inside, and numbers and Booleans become
/// text. `None` and `()` leave out a header or body. Anything else is an error,
/// which names the part and its type. It shows no value except a status that is
/// out of range. A header that
/// HTTP can't carry is logged and left out, as the text may come from a visitor.
pub(crate) fn make_sendable(map: &mut HashMap<String, Value>) -> crate::error::Result<()> {
    if let Some(status) = map.get_mut("status") {
        let value = std::mem::replace(status, Value::Unit).unwrapped();
        match value {
            Value::Int(100..=999) => *status = value,
            Value::Int(code) => {
                return Err(unsendable("status is", &code.to_string(), "100 to 999"))
            }
            other => {
                return Err(unsendable(
                    "status is",
                    &described(&other),
                    "a whole number",
                ))
            }
        }
    }
    if let Some(body) = map.get_mut("body") {
        let text = text_to_send(std::mem::replace(body, Value::Unit))
            .map_err(|found| unsendable("body is", &found, "text"))?;
        *body = Value::String(text.unwrap_or_default());
    }
    let Some(headers) = map.get_mut("headers") else {
        return Ok(());
    };
    let value = std::mem::replace(headers, Value::Unit).unwrapped();
    let mut fields = match value {
        Value::Map(fields) => fields,
        Value::Unit => HashMap::new(),
        other if other.is_none() => HashMap::new(),
        other => return Err(unsendable("headers are", &described(&other), "a map")),
    };
    for (name, value) in &mut fields {
        let bad = |found: String| unsendable(&format!("'{name}' header is"), &found, "text");
        *value = match std::mem::replace(value, Value::Unit).unwrapped() {
            Value::Array(items) => {
                let mut lines = Vec::with_capacity(items.len());
                for item in &items {
                    let text = text_to_send(item.clone()).map_err(bad)?;
                    lines.extend(text.and_then(|text| header_line(name, text)));
                }
                Value::array(lines)
            }
            value => text_to_send(value)
                .map_err(bad)?
                .and_then(|text| header_line(name, text))
                .unwrap_or(Value::Unit),
        };
    }
    fields.retain(|_, value| !matches!(value, Value::Unit));
    *headers = Value::Map(fields);
    Ok(())
}

/// The text of one value, `None` if there is nothing to send, or what was found.
fn text_to_send(value: Value) -> std::result::Result<Option<String>, String> {
    match value.unwrapped() {
        Value::String(text) => Ok(Some(text)),
        value @ (Value::Int(_) | Value::Float(_) | Value::Bool(_)) => Ok(Some(value.to_string())),
        Value::Unit => Ok(None),
        value if value.is_none() => Ok(None),
        other => Err(described(&other)),
    }
}

fn header_line(name: &str, text: String) -> Option<Value> {
    use axum::http::{HeaderName, HeaderValue};
    let problem = if HeaderName::try_from(name).is_err() {
        "its name isn't a valid header name"
    } else if HeaderValue::from_str(&text).is_err() {
        "its value has a line break or another control character"
    } else {
        return Some(Value::String(text));
    };
    eprintln!("[WARN] response header {name:?} was left out: {problem}");
    None
}

fn described(value: &Value) -> String {
    match value {
        Value::EnumValue {
            enum_name, variant, ..
        } if enum_name == "Result" && variant == "Err" => "an Err".to_string(),
        value if value.is_none() => "None".to_string(),
        value => {
            let name = value.type_name();
            let article = if name.starts_with(['A', 'E', 'I', 'O', 'U']) {
                "an"
            } else {
                "a"
            };
            format!("{article} {name}")
        }
    }
}

fn unsendable(part: &str, found: &str, wanted: &str) -> crate::error::IntentError {
    crate::error::IntentError::type_error(format!(
        "the response's {part} {found}, but it must be {wanted}"
    ))
    .without_source()
}

/// A serializable HTTP response that can be sent back from the interpreter
#[derive(Debug, Clone)]
pub struct BridgeResponse {
    /// HTTP status code
    pub status: u16,
    /// Response headers (Vec allows multiple headers with same name, e.g., Set-Cookie)
    pub headers: Vec<(String, String)>,
    /// Response body
    pub body: String,
    /// Server-Sent Events stream requested by `sse()`. Only a description:
    /// the subscription is created on the async side if this response is sent.
    pub sse: Option<crate::stdlib::realtime::SseSpec>,
    /// WebSocket accepted by this response. Only a description: the async
    /// side upgrades the connection if this response is sent and succeeds.
    pub ws: Option<crate::stdlib::websocket::WsSpec>,
    /// A path and validated response options. Only the async sender opens it.
    pub file: Option<Arc<super::http_server::FileSpec>>,
}

impl BridgeResponse {
    pub(crate) fn route_changed() -> Self {
        Self::error(503, "Route changed during upload. Retry the request.")
    }

    /// Create from NTNT Value (handler response)
    pub fn from_value(value: &Value) -> Self {
        match value {
            Value::Map(map) => {
                let status = match map.get("status") {
                    Some(Value::Int(s)) => *s as u16,
                    _ => 200,
                };

                let body = match map.get("body") {
                    Some(Value::String(b)) => b.clone(),
                    _ => String::new(),
                };

                // Flatten headers - arrays become multiple entries with same key (e.g., Set-Cookie)
                let mut headers = Vec::new();
                if let Some(Value::Map(h)) = map.get("headers") {
                    for (k, v) in h {
                        match v {
                            Value::String(val) => {
                                headers.push((k.clone(), val.clone()));
                            }
                            Value::Array(arr) => {
                                // Array values emit multiple headers with same key
                                for item in arr {
                                    if let Value::String(val) = item {
                                        headers.push((k.clone(), val.clone()));
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }

                let ws = match crate::stdlib::websocket::spec_from_response(map) {
                    None => None,
                    Some(Ok(spec)) => Some(spec),
                    Some(Err(error)) => {
                        eprintln!("[ERROR] websocket() response: {error}");
                        return BridgeResponse::error(500, "Internal Server Error");
                    }
                };
                BridgeResponse {
                    status,
                    headers,
                    body,
                    sse: crate::stdlib::realtime::spec_from_response(map),
                    ws,
                    file: match map.get("_send_file") {
                        Some(Value::FileResponse(spec)) => Some(Arc::clone(spec)),
                        _ => None,
                    },
                }
            }
            _ => BridgeResponse {
                status: 500,
                headers: Vec::new(),
                body: "Handler did not return a valid response".to_string(),
                sse: None,
                ws: None,
                file: None,
            },
        }
    }

    /// Create an error response
    pub fn error(status: u16, message: &str) -> Self {
        BridgeResponse {
            status,
            headers: vec![(
                "content-type".to_string(),
                "text/plain; charset=utf-8".to_string(),
            )],
            body: message.to_string(),
            sse: None,
            ws: None,
            file: None,
        }
    }

    /// Create a not found response
    pub fn not_found() -> Self {
        Self::error(404, "Not Found")
    }
}

/// Message sent from async handlers to the interpreter thread
pub struct HandlerRequest {
    /// The HTTP request data
    pub request: BridgeRequest,
    /// Channel to send the response back
    pub reply_tx: oneshot::Sender<BridgeResponse>,
    /// Set instead of a route when the path is in a static folder that runs
    /// middleware.
    pub(crate) guarded: Option<super::http_server::GuardedFile>,
    /// The body's share of the memory for request bodies.
    pub(crate) held: Option<super::upload_space::CompleteBody>,
    /// Set to run the route's `before_body` function instead of its handler.
    /// It gets the version of the code that let the request through. Without
    /// one, the response is a refusal.
    pub(crate) before_body: Option<oneshot::Sender<u64>>,
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum RouteRefresh {
    #[default]
    AtDispatch,
    BeforeBody,
    Published,
}

/// The route whose policy was used to read a development request. Another
/// request may have reloaded the server while this one's body was streaming.
#[derive(Clone)]
pub(crate) struct PreparedRoute {
    pub refresh: RouteRefresh,
    pub id: Option<Arc<str>>,
    pub body: super::http_server::RouteBody,
    /// The version of the code whose `before_body` let this request through.
    pub approved_by: Option<u64>,
}

impl PreparedRoute {
    /// Whether a reload has put a different route or body policy in its place.
    pub(crate) fn is_stale(&self, route: &super::http_server::Route) -> bool {
        self.approved_by
            .is_some_and(|code| code != super::websocket::code_generation())
            || self.body != route.body
            || self.id.as_deref().and_then(|id| id.split_once(' '))
                != Some((&route.method, &route.pattern))
    }
}

pub(crate) enum WorkerRequest {
    Refresh {
        method: String,
        path: String,
        ready: oneshot::Sender<bool>,
    },
    Handle(Box<HandlerRequest>, Option<PreparedRoute>),
}

impl WorkerRequest {
    /// The request line, for the log.
    pub(crate) fn label(&self) -> String {
        match self {
            Self::Refresh { method, path, .. } => format!("{method} {path}"),
            Self::Handle(work, _) => format!("{} {}", work.request.method, work.request.path),
        }
    }
}

#[derive(Clone)]
enum Channel {
    Direct(flume::Sender<HandlerRequest>),
    Workers {
        shared: flume::Sender<WorkerRequest>,
        primary: flume::Sender<WorkerRequest>,
        serving: Arc<AtomicBool>,
    },
}

/// Handle to send requests to the interpreter worker pool
#[derive(Clone)]
pub struct InterpreterHandle {
    tx: Channel,
    budget: Budget,
}

#[derive(Clone)]
enum Budget {
    Process,
    Fixture(Option<Arc<super::rate_limit::Limiter>>),
}

impl InterpreterHandle {
    /// Create a new handle with the given sender
    pub fn new(tx: flume::Sender<HandlerRequest>) -> Self {
        InterpreterHandle {
            tx: Channel::Direct(tx),
            budget: Budget::Process,
        }
    }

    pub(crate) fn for_workers(
        shared: flume::Sender<WorkerRequest>,
        primary: Option<flume::Sender<WorkerRequest>>,
        serving: Arc<AtomicBool>,
        test: bool,
    ) -> Result<Self> {
        let budget = if test {
            Budget::Fixture(super::rate_limit::from_env()?.map(Arc::new))
        } else {
            Budget::Process
        };
        Ok(Self {
            tx: Channel::Workers {
                primary: primary.unwrap_or_else(|| shared.clone()),
                serving,
                shared,
            },
            budget,
        })
    }

    /// No HTTP request is sent until routing and body conversion are complete.
    pub(crate) async fn refresh_routes(
        &self,
        method: &str,
        path: &str,
    ) -> Result<Option<RouteRefresh>> {
        let Channel::Workers {
            primary, serving, ..
        } = &self.tx
        else {
            return Ok(Some(RouteRefresh::BeforeBody));
        };
        // A handler can be waiting for a POST to this same listener. While
        // worker 0 runs application code, use its last published policy;
        // the receiving worker still verifies the route and limit at dispatch.
        if serving.load(Ordering::Acquire) {
            return Ok(Some(RouteRefresh::Published));
        }
        let (ready, wait) = oneshot::channel();
        primary
            .send_async(WorkerRequest::Refresh {
                method: method.to_owned(),
                path: path.to_owned(),
                ready,
            })
            .await
            .map_err(|_| IntentError::runtime_error("Interpreter channel closed"))?;
        wait.await
            .map(|usable| usable.then_some(RouteRefresh::BeforeBody))
            .map_err(|_| IntentError::runtime_error("Interpreter did not respond"))
    }

    pub(crate) fn limiter(&self) -> Option<&super::rate_limit::Limiter> {
        match &self.budget {
            Budget::Process => super::rate_limit::limiter(),
            Budget::Fixture(local) => local.as_deref(),
        }
    }

    /// Send a request to the interpreter and wait for response
    pub async fn call(&self, request: BridgeRequest) -> Result<BridgeResponse> {
        self.call_prepared(request, None, None, None).await
    }

    pub(crate) async fn call_prepared(
        &self,
        request: BridgeRequest,
        route: Option<PreparedRoute>,
        guarded: Option<super::http_server::GuardedFile>,
        held: Option<super::upload_space::CompleteBody>,
    ) -> Result<BridgeResponse> {
        self.send(request, route, guarded, held, None).await
    }

    /// Ask the route's `before_body` function about a request without its body.
    /// `Ok` is the version of the code that let it through, `Err` the refusal.
    pub(crate) async fn call_before_body(
        &self,
        request: BridgeRequest,
        route: Option<PreparedRoute>,
    ) -> Result<std::result::Result<u64, BridgeResponse>> {
        let (approve, mut approved) = oneshot::channel();
        let answer = self.send(request, route, None, None, Some(approve)).await?;
        // Sent before the answer, if at all.
        Ok(approved.try_recv().map_err(|_| answer))
    }

    async fn send(
        &self,
        request: BridgeRequest,
        route: Option<PreparedRoute>,
        guarded: Option<super::http_server::GuardedFile>,
        held: Option<super::upload_space::CompleteBody>,
        before_body: Option<oneshot::Sender<u64>>,
    ) -> Result<BridgeResponse> {
        let (reply_tx, reply_rx) = oneshot::channel();
        #[cfg(test)]
        let path = request.path.clone();

        let handler_request = HandlerRequest {
            request,
            reply_tx,
            guarded,
            held,
            before_body,
        };

        match &self.tx {
            Channel::Direct(tx) => tx.send_async(handler_request).await.map_err(|_| ()),
            Channel::Workers {
                shared, primary, ..
            } => {
                // Keep the routing decision made before body intake even
                // if worker 0 became busy while the upload streamed.
                let tx = if route
                    .as_ref()
                    .is_some_and(|r| r.refresh == RouteRefresh::BeforeBody)
                {
                    primary
                } else {
                    shared
                };
                tx.send_async(WorkerRequest::Handle(Box::new(handler_request), route))
                    .await
                    .map_err(|_| ())
            }
        }
        .map_err(|_| IntentError::runtime_error("Interpreter channel closed"))?;
        #[cfg(test)]
        trace_queued(&path);

        reply_rx
            .await
            .map_err(|_| IntentError::runtime_error("Interpreter did not respond".to_string()))
    }
}

/// Unit-test builds only: with `NTNT_TEST_TRACE_QUEUE` set, print a line once
/// a request is queued for the workers, so a test can wait for that event
/// rather than a duration. Absent from library and CLI builds.
#[cfg(test)]
fn trace_queued(path: &str) {
    if std::env::var_os("NTNT_TEST_TRACE_QUEUE").is_some() {
        println!("HTTP_QUEUED {path}");
    }
}

/// Configuration for the interpreter bridge
pub struct BridgeConfig {
    /// Channel buffer size (number of pending requests)
    pub channel_buffer: usize,
}

impl Default for BridgeConfig {
    fn default() -> Self {
        BridgeConfig {
            channel_buffer: 1024,
        }
    }
}

/// Create a channel pair for interpreter communication (MPMC via flume)
pub fn create_channel(
    config: &BridgeConfig,
) -> (
    flume::Sender<HandlerRequest>,
    flume::Receiver<HandlerRequest>,
) {
    flume::bounded(config.channel_buffer)
}

/// Wrapper to make InterpreterHandle work with Axum's State extractor
pub type SharedHandle = Arc<InterpreterHandle>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_bridge_request_exposes_body_bytes_only_for_multipart() {
        let mut req = BridgeRequest {
            method: "POST".to_string(),
            path: "/upload".to_string(),
            url: "/upload".to_string(),
            query: "".to_string(),
            query_params: HashMap::new(),
            params: HashMap::new(),
            headers: [("content-type".to_string(), "application/json".to_string())]
                .into_iter()
                .collect(),
            body: "{}".to_string(),
            body_bytes: vec![1, 2, 3],
            body_file: None,
            id: "req-json".to_string(),
            ip: "203.0.113.99".to_string(),
            peer_ip: "127.0.0.1".to_string(),
            client_ip: "127.0.0.1".to_string(),
            protocol: "http".to_string(),
        };

        let value = req.to_value();
        assert!(matches!(&value, Value::Map(map) if !map.contains_key("body_file")));
        match value {
            Value::Map(map) => match map.get("body_bytes") {
                Some(Value::Array(bytes)) => assert!(bytes.is_empty()),
                other => panic!("Expected empty body_bytes array, got {:?}", other),
            },
            other => panic!("Expected Map, got {:?}", other),
        }

        req.headers.insert(
            "content-type".to_string(),
            "multipart/form-data; boundary=ntnt".to_string(),
        );
        let raw = req.body_bytes.as_ptr();
        let value = req.into_value();
        match value {
            Value::Map(map) => match map.get("body_bytes") {
                Some(value @ Value::Array(bytes)) => {
                    assert_eq!(value.as_packed_bytes().unwrap().as_ptr(), raw);
                    let parsed: Vec<i64> = bytes
                        .iter()
                        .map(|value| match value {
                            Value::Int(n) => *n,
                            other => panic!("Expected Int byte, got {:?}", other),
                        })
                        .collect();
                    assert_eq!(parsed, vec![1, 2, 3]);
                }
                other => panic!("Expected populated body_bytes array, got {:?}", other),
            },
            other => panic!("Expected Map, got {:?}", other),
        }
    }

    #[test]
    fn test_bridge_request_to_value() {
        let req = BridgeRequest {
            method: "GET".to_string(),
            path: "/users/42".to_string(),
            url: "/users/42?foo=bar".to_string(),
            query: "foo=bar".to_string(),
            query_params: [("foo".to_string(), "bar".to_string())]
                .into_iter()
                .collect(),
            params: [("id".to_string(), "42".to_string())].into_iter().collect(),
            headers: [("content-type".to_string(), "application/json".to_string())]
                .into_iter()
                .collect(),
            body: "".to_string(),
            body_bytes: Vec::new(),
            body_file: None,
            id: "req-123".to_string(),
            ip: "203.0.113.99".to_string(),
            peer_ip: "127.0.0.1".to_string(),
            client_ip: "127.0.0.1".to_string(),
            protocol: "http".to_string(),
        };

        let value = req.to_value();

        if let Value::Map(map) = value {
            match map.get("method") {
                Some(Value::String(m)) => assert_eq!(m, "GET"),
                _ => panic!("Expected method"),
            }
            match map.get("path") {
                Some(Value::String(p)) => assert_eq!(p, "/users/42"),
                _ => panic!("Expected path"),
            }
            match map.get("peer_ip") {
                Some(Value::String(ip)) => assert_eq!(ip, "127.0.0.1"),
                _ => panic!("Expected immutable socket peer IP"),
            }
            if let Some(Value::Map(params)) = map.get("params") {
                match params.get("id") {
                    Some(Value::String(id)) => assert_eq!(id, "42"),
                    _ => panic!("Expected id param"),
                }
            }
            match map.get("body_bytes") {
                Some(Value::Array(bytes)) => assert!(bytes.is_empty()),
                _ => panic!("Expected body_bytes array"),
            }
        } else {
            panic!("Expected Map");
        }
    }

    #[test]
    fn test_bridge_response_from_value() {
        let mut headers = HashMap::new();
        headers.insert(
            "content-type".to_string(),
            Value::String("application/json".to_string()),
        );

        let mut map = HashMap::new();
        map.insert("status".to_string(), Value::Int(201));
        map.insert("body".to_string(), Value::String("{\"id\":1}".to_string()));
        map.insert("headers".to_string(), Value::Map(headers));

        let value = Value::Map(map);
        let response = BridgeResponse::from_value(&value);

        assert_eq!(response.status, 201);
        assert_eq!(response.body, "{\"id\":1}");
        assert!(response
            .headers
            .contains(&("content-type".to_string(), "application/json".to_string())));
    }

    #[test]
    fn test_bridge_response_array_headers() {
        // Test that array header values become multiple headers (for Set-Cookie)
        let mut headers = HashMap::new();
        headers.insert(
            "set-cookie".to_string(),
            Value::array(vec![
                Value::String("session=abc123; Path=/".to_string()),
                Value::String("theme=dark; Path=/".to_string()),
            ]),
        );

        let mut map = HashMap::new();
        map.insert("status".to_string(), Value::Int(200));
        map.insert("body".to_string(), Value::String("OK".to_string()));
        map.insert("headers".to_string(), Value::Map(headers));

        let value = Value::Map(map);
        let response = BridgeResponse::from_value(&value);

        // Should have 2 set-cookie headers
        let set_cookie_count = response
            .headers
            .iter()
            .filter(|(k, _)| k == "set-cookie")
            .count();
        assert_eq!(set_cookie_count, 2);
        assert!(response.headers.contains(&(
            "set-cookie".to_string(),
            "session=abc123; Path=/".to_string()
        )));
        assert!(response
            .headers
            .contains(&("set-cookie".to_string(), "theme=dark; Path=/".to_string())));
    }

    #[test]
    fn test_bridge_response_error() {
        let response = BridgeResponse::error(500, "Internal Server Error");
        assert_eq!(response.status, 500);
        assert_eq!(response.body, "Internal Server Error");
    }

    #[tokio::test]
    async fn test_channel_creation() {
        let config = BridgeConfig::default();
        let (tx, rx) = create_channel(&config);

        // Spawn a mock "interpreter" that echoes back
        tokio::spawn(async move {
            if let Ok(req) = rx.recv_async().await {
                let response = BridgeResponse {
                    status: 200,
                    headers: Vec::new(),
                    body: format!("Echo: {}", req.request.path),
                    sse: None,
                    ws: None,
                    file: None,
                };
                let _ = req.reply_tx.send(response);
            }
        });

        let handle = InterpreterHandle::new(tx);
        let request = BridgeRequest {
            method: "GET".to_string(),
            path: "/test".to_string(),
            url: "/test".to_string(),
            query: "".to_string(),
            query_params: HashMap::new(),
            params: HashMap::new(),
            headers: HashMap::new(),
            body: "".to_string(),
            body_bytes: Vec::new(),
            body_file: None,
            id: "1".to_string(),
            ip: "203.0.113.99".to_string(),
            peer_ip: "127.0.0.1".to_string(),
            client_ip: "127.0.0.1".to_string(),
            protocol: "http".to_string(),
        };

        let response = handle.call(request).await.unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.body, "Echo: /test");
    }
}
